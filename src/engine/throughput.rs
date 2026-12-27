use crate::constants::THROUGHPUT_SAMPLE_INTERVAL;
use crate::engine::cloudflare::CloudflareClient;
use crate::engine::latency::run_latency_probes;
use crate::engine::wait_if_paused_or_cancelled;
use crate::model::{LatencySummary, Phase, RunConfig, TestEvent, ThroughputSummary};
use anyhow::{Context, Result};
use bytes::Bytes;
use futures::{stream, StreamExt};
use reqwest::StatusCode;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Chunk size for upload stream generation (64 KB)
const UPLOAD_CHUNK_SIZE: u64 = 64 * 1024;
const MIN_DOWNLOAD_BYTES_PER_REQ: u64 = 100_000;

fn throughput_summary(bytes: u64, duration: Duration, mbps_samples: &[f64]) -> ThroughputSummary {
    // Compute metrics using the same method as metrics.rs for consistency
    let fallback_mbps = || {
        let secs = duration.as_secs_f64().max(1e-9);
        let bps = (bytes as f64) / secs;
        let mbps = (bps * 8.0) / 1_000_000.0;
        (mbps, mbps, mbps, mbps)
    };

    let (mean_mbps, median_mbps, p25_mbps, p75_mbps, p95_mbps, p99_mbps) =
        crate::metrics::compute_sample_metrics(mbps_samples)
            .map(|m| (m.mean, m.median, m.p25, m.p75, m.p95, m.p99))
            .unwrap_or_else(|| {
                let (mean, med, p25, p75) = fallback_mbps();
                (mean, med, p25, p75, mean, mean)
            });

    let mbps = mean_mbps;

    ThroughputSummary {
        bytes,
        duration_ms: duration.as_millis() as u64,
        mbps,
        mean_mbps: Some(mean_mbps),
        median_mbps: Some(median_mbps),
        p25_mbps: Some(p25_mbps),
        p75_mbps: Some(p75_mbps),
        p95_mbps: Some(p95_mbps),
        p99_mbps: Some(p99_mbps),
    }
}

/// Steady-state view of a phase: excludes the ramp-up (the first
/// `STEADY_STATE_RAMP_FRACTION` of the phase, at least `STEADY_STATE_MIN_RAMP`)
/// from the byte counters AND the per-tick rate samples, so slow start does
/// not drag the reported throughput down. `samples[i]` is (active time at
/// tick i, cumulative bytes at tick i); `mbps_samples[i]` is the rate over
/// the interval ending at tick i. Returns `None` when there is no usable
/// steady window (caller falls back to the whole phase).
fn steady_state_view<'a>(
    samples: &[(Duration, u64)],
    mbps_samples: &'a [f64],
    total_duration: Duration,
) -> Option<(u64, Duration, &'a [f64])> {
    if samples.len() < 2 {
        return None;
    }
    let ramp = total_duration
        .mul_f64(crate::constants::STEADY_STATE_RAMP_FRACTION)
        .max(crate::constants::STEADY_STATE_MIN_RAMP);
    let start_idx = samples.iter().position(|(t, _)| *t >= ramp)?;
    let (t_start, b_start) = samples[start_idx];
    let (t_end, b_end) = *samples.last().unwrap();
    let window = t_end.saturating_sub(t_start);
    if window < THROUGHPUT_SAMPLE_INTERVAL {
        return None;
    }
    // mbps_samples[i] covers the interval ending at samples[i]; the intervals
    // fully inside the window start at start_idx + 1.
    let steady = &mbps_samples[(start_idx + 1).min(mbps_samples.len())..];
    Some((b_end.saturating_sub(b_start), window, steady))
}

#[derive(Default)]
struct InterfaceCounter {
    bytes: Arc<AtomicU64>,
    previous: u64,
    sum_mbps: f64,
    rates: Vec<f64>,
}

struct TransferCounters {
    interfaces: Vec<InterfaceCounter>,
}

impl TransferCounters {
    fn for_run(cfg: &RunConfig) -> Self {
        Self::new(cfg.additional_interfaces.len() + 1)
    }

    fn new(count: usize) -> Self {
        Self {
            interfaces: (0..count).map(|_| InterfaceCounter::default()).collect(),
        }
    }

    fn worker(&self, index: usize) -> Arc<AtomicU64> {
        self.interfaces[index % self.interfaces.len()].bytes.clone()
    }

    fn resume(&mut self) {
        for counter in &mut self.interfaces {
            counter.previous = counter.bytes.load(Ordering::Relaxed);
        }
    }

    fn total(&self) -> u64 {
        self.interfaces
            .iter()
            .map(|counter| counter.bytes.load(Ordering::Relaxed))
            .sum()
    }

    fn sample(&mut self, elapsed: Duration) -> (u64, f64, Vec<f64>) {
        let seconds = elapsed.as_secs_f64().max(1e-9);
        let mut total = 0;
        let mut previous_total = 0;
        let mut averages = Vec::new();
        let multi = self.interfaces.len() > 1;
        for counter in &mut self.interfaces {
            let bytes = counter.bytes.load(Ordering::Relaxed);
            total += bytes;
            previous_total += counter.previous;
            if multi {
                // A failed upload reverses bytes on this interface alone.
                let delta = i128::from(bytes) - i128::from(counter.previous);
                let mbps = delta as f64 / seconds * 8.0 / 1_000_000.0;
                counter.rates.push(mbps);
                counter.sum_mbps += mbps;
                averages.push(counter.sum_mbps.max(0.0) / counter.rates.len() as f64);
            }
            counter.previous = bytes;
        }
        let delta = total.saturating_sub(previous_total);
        (total, delta as f64 / seconds, averages)
    }

    fn summarize(
        &self,
        samples: &[(Duration, u64)],
        mbps_samples: &[f64],
        duration: Duration,
    ) -> (ThroughputSummary, Vec<f64>) {
        let (bytes, window, steady) = steady_state_view(samples, mbps_samples, duration)
            .unwrap_or_else(|| (self.total(), duration, mbps_samples));
        let mut summary = throughput_summary(bytes, window, steady);
        if self.interfaces.len() == 1 {
            return (summary, Vec::new());
        }

        // Use the same suffix of ticks, including the whole-phase fallback.
        // A rollback can cross the ramp boundary. Clamp each interface only
        // after averaging, so it never subtracts from another interface.
        let start = mbps_samples.len() - steady.len();
        let rates: Vec<_> = self
            .interfaces
            .iter()
            .map(|counter| {
                let ticks = &counter.rates[start..];
                ticks.iter().sum::<f64>().max(0.0) / ticks.len().max(1) as f64
            })
            .collect();
        summary.mbps = rates.iter().sum();
        summary.mean_mbps = Some(summary.mbps);
        (summary, rates)
    }
}

async fn finish_workers(
    handles: Vec<tokio::task::JoinHandle<bool>>,
    cfg: &RunConfig,
    phase: Phase,
    cancel: &AtomicBool,
) -> Result<()> {
    let results = futures::future::join_all(handles).await;
    if cfg.additional_interfaces.is_empty() || cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    let interfaces: Vec<_> = cfg
        .interface
        .iter()
        .chain(&cfg.additional_interfaces)
        .collect();
    let mut active = vec![false; interfaces.len()];
    for (index, result) in results.into_iter().enumerate() {
        // Workers cycle through interfaces in the order that we spawn them.
        active[index % interfaces.len()] |= result.context("Throughput worker failed")?;
    }
    let missing: Vec<_> = interfaces
        .into_iter()
        .zip(active)
        .filter_map(|(name, used)| (!used).then_some(name.as_str()))
        .collect();
    anyhow::ensure!(
        missing.is_empty(),
        "{phase:?} failed. Zero bytes transferred on {}",
        missing.join(", ")
    );
    Ok(())
}

pub async fn run_download_with_loaded_latency(
    client: &CloudflareClient,
    cfg: &RunConfig,
    event_tx: &mpsc::Sender<TestEvent>,
    paused: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
) -> Result<(ThroughputSummary, LatencySummary, Vec<f64>)> {
    // A cancel that arrived before this phase: don't spawn workers at all.
    if cancel.load(Ordering::Relaxed) {
        let (summary, rates) = TransferCounters::for_run(cfg).summarize(&[], &[], Duration::ZERO);
        return Ok((summary, LatencySummary::failed(), rates));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut counters = TransferCounters::for_run(cfg);
    let errors = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::new();
    for (index, client_http) in client.worker_clients(cfg.concurrency).enumerate() {
        let http = client_http.clone();
        let base_url = client.down_url();
        let meas_id = client.meas_id.clone();
        let mut bytes_per_req = cfg.download_bytes_per_req;
        let stop2 = stop.clone();
        let total2 = counters.worker(index);
        let errors2 = errors.clone();
        let paused_w = paused.clone();
        let ev_dl = event_tx.clone();

        handles.push(tokio::spawn(async move {
            let mut transferred = false;
            while !stop2.load(Ordering::Relaxed) {
                // Paused means paused: stop pulling bytes so the link is
                // actually idle, not just unsampled.
                if paused_w.load(Ordering::Relaxed) {
                    tokio::time::sleep(crate::constants::PAUSE_POLL_INTERVAL).await;
                    continue;
                }
                let mut url = base_url.clone();
                url.query_pairs_mut()
                    .append_pair("measId", &meas_id)
                    .append_pair("bytes", &bytes_per_req.to_string());

                let resp = match http.get(url).send().await {
                    Ok(r) => r,
                    Err(_) => {
                        errors2.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(crate::constants::WORKER_ERROR_BACKOFF).await;
                        continue;
                    }
                };

                if !resp.status().is_success() {
                    errors2.fetch_add(1, Ordering::Relaxed);
                    if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                        let next = (bytes_per_req / 2).max(MIN_DOWNLOAD_BYTES_PER_REQ);
                        if next < bytes_per_req {
                            bytes_per_req = next;
                            let _ = ev_dl
                                .send(TestEvent::Info {
                                    message: format!(
                                        "Download: 429 from server, reducing bytes per request to {}",
                                        bytes_per_req
                                    ),
                                })
                                .await;
                        }
                    }
                    tokio::time::sleep(crate::constants::WORKER_ERROR_BACKOFF).await;
                    continue;
                }

                let mut stream = resp.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    let Ok(b) = chunk else { break };
                    transferred |= !b.is_empty() && !stop2.load(Ordering::Relaxed);
                    total2.fetch_add(b.len() as u64, Ordering::Relaxed);
                    if stop2.load(Ordering::Relaxed) || paused_w.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
            transferred
        }));
    }

    // Loaded latency task (during download).
    let (lat_tx, mut lat_rx) = mpsc::channel::<LatencySummary>(1);
    let client2 = client.clone();
    let ev2 = event_tx.clone();
    let paused2 = paused.clone();
    let cancel2 = cancel.clone();
    let cfg2 = cfg.clone();
    let lat_handle = tokio::spawn(async move {
        let res = run_latency_probes(
            &client2,
            Phase::Download,
            Some(Phase::Download),
            cfg2.download_duration,
            cfg2.probe_interval_ms,
            cfg2.probe_timeout_ms,
            &ev2,
            paused2,
            cancel2,
        )
        .await
        .unwrap_or_else(|_| LatencySummary::failed());
        let _ = lat_tx.send(res).await;
    });

    // The phase clock counts ACTIVE time only, so a pause neither eats the
    // remaining duration nor leaks into any rate sample.
    let mut active = Duration::ZERO;
    let mut samples: Vec<(Duration, u64)> = Vec::with_capacity(256);
    let mut mbps_samples: Vec<f64> = Vec::with_capacity(256);

    while active < cfg.download_duration {
        let was_paused = paused.load(Ordering::Relaxed);
        if wait_if_paused_or_cancelled(&paused, &cancel).await {
            break;
        }
        if was_paused {
            // Just resumed: restart the rate baseline so no sample spans the pause.
            counters.resume();
        }

        let tick_start = Instant::now();
        tokio::time::sleep(THROUGHPUT_SAMPLE_INTERVAL).await;
        let tick_len = tick_start.elapsed();
        active += tick_len;

        let (now_total, bps_instant, interface_avg_mbps) = counters.sample(tick_len);
        let mbps_instant = (bps_instant * 8.0) / 1_000_000.0;
        samples.push((active, now_total));
        mbps_samples.push(mbps_instant);

        event_tx
            .send(TestEvent::ThroughputTick {
                phase: Phase::Download,
                bytes_total: now_total,
                bps_instant,
                interface_avg_mbps,
            })
            .await
            .ok();
    }

    stop.store(true, Ordering::Relaxed);
    let workers = finish_workers(handles, cfg, Phase::Download, &cancel).await;

    let error_count = errors.load(Ordering::Relaxed);
    if error_count > 0 {
        event_tx
            .send(TestEvent::Info {
                message: format!("Download: {} request(s) failed", error_count),
            })
            .await
            .ok();
    }
    let (dl, rates) = counters.summarize(&samples, &mbps_samples, active);

    // Wait for latency results with a timeout to prevent indefinite hangs
    let loaded_latency = tokio::time::timeout(Duration::from_secs(30), lat_rx.recv())
        .await
        .context("timed out waiting for loaded latency results")?
        .context("loaded latency task ended unexpectedly")?;

    // Ensure the latency probe task has completed
    let _ = lat_handle.await;

    workers?;
    Ok((dl, loaded_latency, rates))
}

pub async fn run_upload_with_loaded_latency(
    client: &CloudflareClient,
    cfg: &RunConfig,
    event_tx: &mpsc::Sender<TestEvent>,
    paused: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
) -> Result<(ThroughputSummary, LatencySummary, Vec<f64>)> {
    // A cancel that arrived before this phase: don't spawn workers at all.
    if cancel.load(Ordering::Relaxed) {
        let (summary, rates) = TransferCounters::for_run(cfg).summarize(&[], &[], Duration::ZERO);
        return Ok((summary, LatencySummary::failed(), rates));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut counters = TransferCounters::for_run(cfg);
    let errors = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::new();
    for (index, client_http) in client.worker_clients(cfg.concurrency).enumerate() {
        let http = client_http.clone();
        let mut url = client.up_url();
        url.query_pairs_mut().append_pair("measId", &client.meas_id);
        let stop2 = stop.clone();
        let total2 = counters.worker(index);
        let errors2 = errors.clone();
        let paused_w = paused.clone();
        let bytes_per_req = cfg.upload_bytes_per_req;
        let multi_interface = !cfg.additional_interfaces.is_empty();

        handles.push(tokio::spawn(async move {
            let mut transferred = false;
            while !stop2.load(Ordering::Relaxed) {
                // Paused means paused: stop pushing bytes so the link is
                // actually idle, not just unsampled.
                if paused_w.load(Ordering::Relaxed) {
                    tokio::time::sleep(crate::constants::PAUSE_POLL_INTERVAL).await;
                    continue;
                }
                // Count bytes as the HTTP client pulls chunks from the stream
                // (backpressure-aware). On failure, subtract what we counted so
                // the live chart stays smooth without permanently over-reporting.
                let chunk = Bytes::from(vec![0u8; UPLOAD_CHUNK_SIZE as usize]);

                let full = bytes_per_req / UPLOAD_CHUNK_SIZE;
                let tail = bytes_per_req % UPLOAD_CHUNK_SIZE;
                let counted = Arc::new(AtomicU64::new(0));

                let total2a = total2.clone();
                let counted_a = counted.clone();
                let chunk_full = chunk.clone();
                let s_full = stream::iter(0..full).map(move |_| {
                    total2a.fetch_add(UPLOAD_CHUNK_SIZE, Ordering::Relaxed);
                    counted_a.fetch_add(UPLOAD_CHUNK_SIZE, Ordering::Relaxed);
                    Ok::<Bytes, std::io::Error>(chunk_full.clone())
                });

                let body_stream = if tail == 0 {
                    s_full.boxed()
                } else {
                    let total2b = total2.clone();
                    let counted_b = counted.clone();
                    let chunk_tail = chunk.slice(..tail as usize);
                    let s_tail = stream::once(async move {
                        total2b.fetch_add(tail, Ordering::Relaxed);
                        counted_b.fetch_add(tail, Ordering::Relaxed);
                        Ok::<Bytes, std::io::Error>(chunk_tail)
                    });
                    s_full.chain(s_tail).boxed()
                };

                let body = reqwest::Body::wrap_stream(body_stream);
                // Abort the in-flight request the moment a pause lands, so
                // "paused" doesn't keep saturating the uplink for a whole body.
                let pause_hit = async {
                    while !paused_w.load(Ordering::Relaxed) {
                        tokio::time::sleep(crate::constants::PAUSE_POLL_INTERVAL).await;
                    }
                };
                tokio::select! {
                    res = async {
                        let response = http.post(url.clone()).body(body).send().await?;
                        if !response.status().is_success() {
                            return Ok(false);
                        }
                        // Read the complete response before reusing its HTTP connection.
                        response.bytes().await?;
                        Ok::<_, reqwest::Error>(true)
                    } => {
                        match res {
                            Ok(true) => transferred |= counted.load(Ordering::Relaxed) > 0,
                            _ => {
                                let rolled_back = counted.load(Ordering::Relaxed);
                                total2.fetch_sub(rolled_back, Ordering::Relaxed);
                                errors2.fetch_add(1, Ordering::Relaxed);
                                if multi_interface {
                                    tokio::time::sleep(crate::constants::WORKER_ERROR_BACKOFF).await;
                                }
                            }
                        }
                    }
                    _ = pause_hit => {
                        // Dropped mid-request: those bytes never fully arrived.
                        let rolled_back = counted.load(Ordering::Relaxed);
                        total2.fetch_sub(rolled_back, Ordering::Relaxed);
                    }
                }
            }
            transferred
        }));
    }

    // Loaded latency task (during upload).
    let (lat_tx, mut lat_rx) = mpsc::channel::<LatencySummary>(1);
    let client2 = client.clone();
    let ev2 = event_tx.clone();
    let paused2 = paused.clone();
    let cancel2 = cancel.clone();
    let cfg2 = cfg.clone();
    let lat_handle = tokio::spawn(async move {
        let res = run_latency_probes(
            &client2,
            Phase::Upload,
            Some(Phase::Upload),
            cfg2.upload_duration,
            cfg2.probe_interval_ms,
            cfg2.probe_timeout_ms,
            &ev2,
            paused2,
            cancel2,
        )
        .await
        .unwrap_or_else(|_| LatencySummary::failed());
        let _ = lat_tx.send(res).await;
    });

    // Active-time phase clock; see the download loop for the pause semantics.
    let mut active = Duration::ZERO;
    let mut samples: Vec<(Duration, u64)> = Vec::with_capacity(256);
    let mut mbps_samples: Vec<f64> = Vec::with_capacity(256);

    while active < cfg.upload_duration {
        let was_paused = paused.load(Ordering::Relaxed);
        if wait_if_paused_or_cancelled(&paused, &cancel).await {
            break;
        }
        if was_paused {
            counters.resume();
        }

        let tick_start = Instant::now();
        tokio::time::sleep(THROUGHPUT_SAMPLE_INTERVAL).await;
        let tick_len = tick_start.elapsed();
        active += tick_len;

        let (now_total, bps_instant, interface_avg_mbps) = counters.sample(tick_len);
        let mbps_instant = (bps_instant * 8.0) / 1_000_000.0;
        samples.push((active, now_total));
        mbps_samples.push(mbps_instant);

        event_tx
            .send(TestEvent::ThroughputTick {
                phase: Phase::Upload,
                bytes_total: now_total,
                bps_instant,
                interface_avg_mbps,
            })
            .await
            .ok();
    }

    // Tick loop has ended — from the user's perspective the upload phase is over.
    // Announce the next phase now so the dashboard updates immediately, even though
    // the worker drain and latency probe await below may take a moment.
    event_tx
        .send(TestEvent::PhaseStarted {
            phase: Phase::PacketLoss,
        })
        .await
        .ok();

    stop.store(true, Ordering::Relaxed);
    let workers = finish_workers(handles, cfg, Phase::Upload, &cancel).await;

    let error_count = errors.load(Ordering::Relaxed);
    if error_count > 0 {
        event_tx
            .send(TestEvent::Info {
                message: format!("Upload: {} request(s) failed", error_count),
            })
            .await
            .ok();
    }
    let (up, rates) = counters.summarize(&samples, &mbps_samples, active);

    // Wait for latency results with a timeout to prevent indefinite hangs
    let loaded_latency = tokio::time::timeout(Duration::from_secs(30), lat_rx.recv())
        .await
        .context("timed out waiting for loaded latency results")?
        .context("loaded latency task ended unexpectedly")?;

    // Ensure the latency probe task has completed
    let _ = lat_handle.await;

    workers?;
    Ok((up, loaded_latency, rates))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Mutex;

    #[test]
    fn interface_rates_group_workers_and_exclude_paused_bytes() {
        let mut counters = TransferCounters::new(2);
        for (worker, bytes) in [125_000, 500_000, 250_000].into_iter().enumerate() {
            counters.worker(worker).fetch_add(bytes, Ordering::Relaxed);
        }
        let (bytes, rate, averages) = counters.sample(Duration::from_secs(1));
        assert_eq!((bytes, rate), (875_000, 875_000.0));
        assert_eq!(averages, [3.0, 4.0]);
        counters.worker(1).fetch_add(250_000, Ordering::Relaxed);
        counters.resume();
        counters.worker(0).fetch_add(125_000, Ordering::Relaxed);
        let (_, rate, averages) = counters.sample(Duration::from_millis(500));
        assert_eq!(rate, 250_000.0);
        assert_eq!(averages, [2.5, 2.0]);
    }

    #[test]
    fn interface_means_use_the_combined_window_and_short_run_fallback() {
        let mut counters = TransferCounters::new(2);
        let mut samples = Vec::new();
        let mut mbps = Vec::new();
        for (i, (a, b)) in [(1, 1), (2, 6), (4, 2)].into_iter().enumerate() {
            counters.worker(0).fetch_add(a * 125_000, Ordering::Relaxed);
            counters.worker(1).fetch_add(b * 125_000, Ordering::Relaxed);
            let (bytes, bps, _) = counters.sample(secs(1));
            samples.push((secs(i as u64 + 1), bytes));
            mbps.push(bps * 8.0 / 1_000_000.0);
            if i == 0 {
                let (short, rates) = counters.summarize(&samples, &mbps, secs(1));
                assert_eq!(rates, [1.0, 1.0]);
                assert_eq!(short.mbps, 2.0);
            }
        }
        let (summary, rates) = counters.summarize(&samples, &mbps, secs(3));
        assert_eq!(rates, [3.0, 4.0]);
        assert_eq!(summary.mbps, 7.0);
        assert_eq!(summary.mean_mbps, Some(7.0));
        assert_eq!(summary.duration_ms, 2000);
    }

    #[test]
    fn failed_upload_only_reverses_the_interface_that_failed() {
        for (sent, expected_rate) in [(375_000, 125_000.0), (250_000, 0.0), (125_000, 0.0)] {
            let mut shared = TransferCounters::new(1);
            let mut split = TransferCounters::new(2);
            let interval = Duration::from_secs(1);
            for counters in [&mut shared, &mut split] {
                counters.worker(0).fetch_add(250_000, Ordering::Relaxed);
                counters.sample(interval);
                // The first request fails after sampling while the second worker uploads.
                counters.worker(0).fetch_sub(250_000, Ordering::Relaxed);
                counters.worker(1).fetch_add(sent, Ordering::Relaxed);
            }

            let (total, rate, _) = shared.sample(interval);
            assert_eq!((total, rate), (sent, expected_rate));
            let (bytes, combined, averages) = split.sample(interval);
            assert_eq!((bytes, combined), (total, rate));
            assert_eq!(averages, [0.0, sent as f64 / 250_000.0]);
            let (summary, rates) = split.summarize(
                &[(interval, 250_000), (interval * 2, sent)],
                &[2.0, combined * 8e-6],
                interval * 2,
            );
            assert_eq!(rates, [0.0, sent as f64 / 125_000.0]);
            assert_eq!(summary.mbps, rates[1]);
        }
    }

    #[test]
    fn one_interface_only_reports_the_combined_rate() {
        let mut counters = TransferCounters::new(1);
        counters.worker(0).fetch_add(100, Ordering::Relaxed);
        counters.worker(1).fetch_add(200, Ordering::Relaxed);
        assert_eq!(
            counters.sample(Duration::from_millis(500)),
            (300, 600.0, vec![])
        );
    }

    #[tokio::test]
    async fn checks_each_interface_across_workers_without_changing_single_interface_runs() {
        let mut cfg = crate::cli::build_config(&crate::cli::Cli::parse_from(["speed"])).unwrap();
        cfg.interface = Some("first".into());
        let cancel = AtomicBool::new(false);
        let workers = |results: &[bool]| {
            results
                .iter()
                .copied()
                .map(|used| tokio::spawn(async move { used }))
                .collect()
        };
        finish_workers(workers(&[false]), &cfg, Phase::Download, &cancel)
            .await
            .unwrap();

        cfg.additional_interfaces.push("second".into());
        finish_workers(
            workers(&[false, true, true]),
            &cfg,
            Phase::Download,
            &cancel,
        )
        .await
        .unwrap();
        let error = finish_workers(workers(&[true, false, true]), &cfg, Phase::Upload, &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Upload failed. Zero bytes transferred on second"
        );
        cancel.store(true, Ordering::Relaxed);
        finish_workers(workers(&[false, false]), &cfg, Phase::Upload, &cancel)
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn failed_interfaces_reject_both_phases_and_limit_upload_retries() {
        // Reqwest rejects this scheme before opening a socket.
        let args =
            crate::cli::Cli::parse_from(["speed", "--base-url", "file:///", "--concurrency", "2"]);
        let mut cfg = crate::cli::build_config(&args).unwrap();
        cfg.interface = Some("first".into());
        cfg.additional_interfaces.push("second".into());
        cfg.download_duration = THROUGHPUT_SAMPLE_INTERVAL;
        cfg.upload_duration = THROUGHPUT_SAMPLE_INTERVAL;
        let client = CloudflareClient::new(&cfg, None).await.unwrap();
        let (events, mut receiver) = mpsc::channel(64);
        let paused = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let download = run_download_with_loaded_latency(
            &client,
            &cfg,
            &events,
            paused.clone(),
            cancel.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            download.to_string(),
            "Download failed. Zero bytes transferred on first, second"
        );
        let upload = run_upload_with_loaded_latency(&client, &cfg, &events, paused, cancel)
            .await
            .unwrap_err();
        assert_eq!(
            upload.to_string(),
            "Upload failed. Zero bytes transferred on first, second"
        );
        let mut failures = None;
        while let Ok(event) = receiver.try_recv() {
            if let TestEvent::Info { message } = event {
                if message.starts_with("Upload:") {
                    failures = Some(message);
                }
            }
        }
        assert_eq!(failures.as_deref(), Some("Upload: 4 request(s) failed"));
    }

    fn read_upload_request(reader: &mut BufReader<TcpStream>) -> std::io::Result<Option<bool>> {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let upload = line.starts_with("POST ");
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "HTTP request headers ended before the blank line",
                ));
            }
            if line == "\r\n" {
                break;
            }
        }
        if upload {
            loop {
                line.clear();
                reader.read_line(&mut line)?;
                let length = usize::from_str_radix(line.trim(), 16)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                if length == 0 {
                    line.clear();
                    reader.read_line(&mut line)?;
                    break;
                }
                let mut chunk = vec![0; length + 2];
                reader.read_exact(&mut chunk)?;
            }
        }
        Ok(Some(upload))
    }

    fn serve_delayed_uploads(
        mut stream: TcpStream,
        stopped: Arc<AtomicBool>,
        uploads: Arc<Mutex<Vec<(SocketAddr, bool)>>>,
    ) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
        let peer = stream.peer_addr()?;
        let mut reader = BufReader::new(stream.try_clone()?);
        while !stopped.load(Ordering::Relaxed) {
            let upload = match read_upload_request(&mut reader) {
                Ok(Some(upload)) => upload,
                Ok(None) => break,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if upload {
                std::thread::sleep(Duration::from_millis(10));
                stream.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n",
                )?;
                let waiting = matches!(
                    stream.peek(&mut [0; 1]),
                    Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
                );
                uploads.lock().unwrap().push((peer, waiting));
                if !waiting {
                    break;
                }
                stream.write_all(b"0\r\n\r\n")?;
            } else {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn upload_waits_for_delayed_response_and_reuses_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let stopped = Arc::new(AtomicBool::new(false));
        let uploads = Arc::new(Mutex::new(Vec::new()));
        let server_stopped = stopped.clone();
        let server_uploads = uploads.clone();
        let server = std::thread::spawn(move || {
            let mut connections = Vec::new();
            while !server_stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let stopped = server_stopped.clone();
                        let uploads = server_uploads.clone();
                        connections.push(std::thread::spawn(move || {
                            serve_delayed_uploads(stream, stopped, uploads)
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("HTTP server could not accept a connection: {error}"),
                }
            }
            for connection in connections {
                connection.join().unwrap().unwrap();
            }
        });
        let args = crate::cli::Cli::parse_from([
            "cloudflare-speed-cli",
            "--base-url",
            &base_url,
            "--concurrency",
            "1",
            "--upload-duration",
            "600ms",
            "--upload-bytes-per-req",
            "64",
            "--probe-interval-ms",
            "1000",
        ]);
        let config = crate::cli::build_config(&args).unwrap();
        let client = CloudflareClient::new(&config, None).await.unwrap();
        let (events, _receiver) = mpsc::channel(128);
        let result = run_upload_with_loaded_latency(
            &client,
            &config,
            &events,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        stopped.store(true, Ordering::Relaxed);
        server.join().unwrap();
        result.unwrap();
        let uploads = uploads.lock().unwrap();
        assert!(
            uploads.len() >= 2,
            "the server must receive repeated uploads"
        );
        assert!(
            uploads.iter().all(|(_, waiting)| *waiting),
            "the client must wait for each chunked response to finish"
        );
        let first_peer = uploads[0].0;
        assert!(
            uploads
                .iter()
                .filter(|(peer, _)| *peer == first_peer)
                .count()
                >= 2,
            "the client must reuse the first upload connection: {uploads:?}"
        );
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// Ten 1s ticks: bytes crawl for the first two ticks (ramp), then advance
    /// a steady 100 bytes/tick. `mbps[i]` is the rate of the interval ending
    /// at tick i.
    fn ramp_fixture() -> (Vec<(Duration, u64)>, Vec<f64>) {
        let bytes = [5u64, 30, 130, 230, 330, 430, 530, 630, 730, 830];
        let samples: Vec<(Duration, u64)> = bytes
            .iter()
            .enumerate()
            .map(|(i, b)| (secs(i as u64 + 1), *b))
            .collect();
        let mut mbps = vec![0.04, 0.2];
        mbps.extend(std::iter::repeat_n(0.8, 8));
        (samples, mbps)
    }

    #[test]
    fn steady_state_view_excludes_ramp_up() {
        let (samples, mbps) = ramp_fixture();
        // 10s phase: ramp = max(20% x 10s, 1s) = 2s, so steady starts at the
        // first tick at/after t=2s (index 1).
        let (bytes, window, steady) = steady_state_view(&samples, &mbps, secs(10)).unwrap();
        assert_eq!(bytes, 830 - 30);
        assert_eq!(window, secs(8));
        assert_eq!(steady, &mbps[2..]);
    }

    #[test]
    fn steady_state_view_none_when_too_short() {
        assert!(steady_state_view(&[], &[], secs(10)).is_none());
        assert!(steady_state_view(&[(secs(1), 100)], &[0.8], secs(1)).is_none());
        // Every tick still inside the ramp: nothing steady to report.
        let samples = vec![
            (Duration::from_millis(200), 10),
            (Duration::from_millis(400), 20),
        ];
        assert!(steady_state_view(&samples, &[0.4, 0.4], secs(10)).is_none());
    }

    #[test]
    fn throughput_summary_uses_sample_percentiles() {
        let s = throughput_summary(1000, secs(1), &[8.0, 8.0, 8.0, 8.0, 8.0]);
        assert!((s.mbps - 8.0).abs() < 1e-9);
        assert_eq!(s.bytes, 1000);
    }

    #[test]
    fn throughput_summary_falls_back_to_bytes_over_duration() {
        // 1_000_000 bytes in 1s = 8 Mbps
        let s = throughput_summary(1_000_000, secs(1), &[]);
        assert!((s.mbps - 8.0).abs() < 1e-6);
    }
}
