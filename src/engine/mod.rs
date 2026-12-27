mod cert;
mod cloudflare;
pub mod dns;
pub mod ip_comparison;
mod latency;
pub mod network_bind;
mod throughput;
pub mod tls;
pub mod traceroute;
mod turn_udp;

use crate::model::{
    DnsSummary, InterfaceResult, IpVersionComparison, Phase, RunConfig, RunResult, TestEvent,
    TlsSummary, TracerouteSummary,
};
use anyhow::Result;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::mpsc;

/// Check if paused, wait while paused, and return true if cancelled.
/// Returns true if the caller should break out of its loop.
pub(crate) async fn wait_if_paused_or_cancelled(paused: &AtomicBool, cancel: &AtomicBool) -> bool {
    while paused.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.load(Ordering::Relaxed)
}

#[derive(Debug, Clone)]
pub enum EngineControl {
    /// Pause (true) or resume (false) the running test
    Pause(bool),
    /// Cancel the test entirely
    Cancel,
}

fn interface_results(
    cfg: &RunConfig,
    download: Vec<f64>,
    upload: Vec<f64>,
) -> Vec<InterfaceResult> {
    let count = cfg.additional_interfaces.len() + 1;
    cfg.interface
        .iter()
        .chain(&cfg.additional_interfaces)
        .zip(download)
        .zip(upload)
        .enumerate()
        .map(
            |(index, ((name, download_mbps), upload_mbps))| InterfaceResult {
                name: name.clone(),
                workers: crate::model::workers_for_interface(cfg.concurrency, count, index),
                download_mbps,
                upload_mbps,
            },
        )
        .collect()
}

pub struct TestEngine {
    cfg: RunConfig,
}

impl TestEngine {
    pub fn new(cfg: RunConfig) -> Self {
        Self { cfg }
    }

    pub async fn run(
        self,
        event_tx: mpsc::Sender<TestEvent>,
        mut control_rx: mpsc::Receiver<EngineControl>,
    ) -> Result<RunResult> {
        // Effective IPv4/IPv6 restriction for the whole run. Validated in
        // `build_config`, so this is expected to succeed here; recomputing
        // keeps a single source of truth rather than threading a stored value.
        let family = network_bind::resolve_ip_family(
            self.cfg.ipv4_only,
            self.cfg.ipv6_only,
            self.cfg.resolved_bind_ip,
        )?;

        let client = cloudflare::CloudflareClient::new(&self.cfg, family).await?;

        let paused = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));

        // Try to get meta from multiple sources in order of preference:
        // 1. /meta endpoint (may have full details)
        // 2. /cdn-cgi/trace endpoint (reliable source for colo, ip, country)
        // 3. Response headers (fallback)
        // Each fetch uses a short timeout so a slow endpoint doesn't block the test.
        let meta_timeout = crate::constants::META_FETCH_TIMEOUT;
        let mut meta: Option<serde_json::Value> =
            match tokio::time::timeout(meta_timeout, cloudflare::fetch_meta(&client)).await {
                Ok(Ok(v)) if !v.as_object().map(|m| m.is_empty()).unwrap_or(true) => Some(v),
                _ => None,
            };

        // If meta is empty or missing colo, try /cdn-cgi/trace
        let has_colo = meta
            .as_ref()
            .and_then(|m| m.get("colo"))
            .and_then(|v| v.as_str())
            .is_some();

        if !has_colo {
            if let Ok(Ok(trace_meta)) =
                tokio::time::timeout(meta_timeout, cloudflare::fetch_trace(&client)).await
            {
                if !trace_meta.as_object().map(|m| m.is_empty()).unwrap_or(true) {
                    // Merge trace_meta into meta
                    if let Some(ref mut existing) = meta {
                        if let (Some(existing_map), Some(trace_map)) =
                            (existing.as_object_mut(), trace_meta.as_object())
                        {
                            for (k, v) in trace_map {
                                if !existing_map.contains_key(k) {
                                    existing_map.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    } else {
                        meta = Some(trace_meta);
                    }
                }
            }
        }

        // Final fallback to response headers
        if meta.is_none() {
            meta =
                tokio::time::timeout(meta_timeout, cloudflare::fetch_meta_from_response(&client))
                    .await
                    .ok()
                    .and_then(Result::ok);
        }

        let locations =
            match tokio::time::timeout(meta_timeout, cloudflare::fetch_locations(&client)).await {
                Ok(Ok(v)) => Some(v),
                _ => None,
            };
        let server = meta
            .as_ref()
            .and_then(|m: &serde_json::Value| {
                m.get("colo").and_then(|v: &serde_json::Value| v.as_str())
            })
            .and_then(|colo| {
                locations
                    .as_ref()
                    .and_then(|loc| cloudflare::map_colo_to_server(loc, colo))
            });

        // Send meta info early so TUI can display server/colo/ip immediately
        if let Some(ref m) = meta {
            event_tx
                .send(TestEvent::MetaInfo { meta: m.clone() })
                .await
                .ok();
        }

        // Control listener.
        let paused2 = paused.clone();
        let cancel2 = cancel.clone();
        let control_handle = tokio::spawn(async move {
            while let Some(msg) = control_rx.recv().await {
                match msg {
                    EngineControl::Pause(p) => paused2.store(p, Ordering::Relaxed),
                    EngineControl::Cancel => {
                        cancel2.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        });

        // Run diagnostic tests before the main speed test
        let mut dns_summary: Option<DnsSummary> = None;
        let mut tls_summary: Option<TlsSummary> = None;
        let mut ip_comparison_result: Option<IpVersionComparison> = None;
        let mut traceroute_summary: Option<TracerouteSummary> = None;
        let mut external_ipv4: Option<String> = None;
        let mut external_ipv6: Option<String> = None;

        // DNS Resolution measurement
        if self.cfg.measure_dns && !cancel.load(Ordering::Relaxed) {
            if let Some(hostname) = dns::extract_hostname(&self.cfg.base_url) {
                event_tx
                    .send(TestEvent::Info {
                        message: format!("Measuring DNS resolution for {}...", hostname),
                    })
                    .await
                    .ok();

                match dns::measure_dns_resolution(&hostname, family).await {
                    Ok(summary) => {
                        event_tx
                            .send(TestEvent::DiagnosticDns {
                                summary: summary.clone(),
                            })
                            .await
                            .ok();
                        dns_summary = Some(summary);
                    }
                    Err(e) => {
                        event_tx
                            .send(TestEvent::Info {
                                message: format!("DNS measurement failed: {}", e),
                            })
                            .await
                            .ok();
                    }
                }
            }
        }

        // TLS Handshake measurement
        if self.cfg.measure_tls && !cancel.load(Ordering::Relaxed) {
            if let Some((hostname, port)) = tls::extract_host_port(&self.cfg.base_url) {
                event_tx
                    .send(TestEvent::Info {
                        message: format!("Measuring TLS handshake with {}:{}...", hostname, port),
                    })
                    .await
                    .ok();

                match tls::measure_tls_handshake(
                    &hostname,
                    port,
                    self.cfg.certificate_path.as_deref(),
                    self.cfg.interface.as_deref(),
                    self.cfg.resolved_bind_ip,
                    family,
                )
                .await
                {
                    Ok(summary) => {
                        event_tx
                            .send(TestEvent::DiagnosticTls {
                                summary: summary.clone(),
                            })
                            .await
                            .ok();
                        tls_summary = Some(summary);
                    }
                    Err(e) => {
                        event_tx
                            .send(TestEvent::Info {
                                message: format!("TLS measurement failed: {}", e),
                            })
                            .await
                            .ok();
                    }
                }
            }
        }

        // Fetch external IPs (runs in parallel, part of default diagnostics)
        if self.cfg.measure_dns && !cancel.load(Ordering::Relaxed) {
            let (v4, v6) = dns::fetch_external_ips(
                &self.cfg.base_url,
                self.cfg.interface.as_deref(),
                self.cfg.resolved_bind_ip,
                self.cfg.proxy.as_deref(),
                self.cfg.certificate_path.as_deref(),
                family,
            )
            .await;
            external_ipv4 = v4.clone();
            external_ipv6 = v6.clone();
            event_tx
                .send(TestEvent::ExternalIps { ipv4: v4, ipv6: v6 })
                .await
                .ok();
        }

        // IPv4 vs IPv6 comparison
        if self.cfg.compare_ip_versions && !cancel.load(Ordering::Relaxed) {
            event_tx
                .send(TestEvent::Info {
                    message: "Comparing IPv4 vs IPv6 performance...".to_string(),
                })
                .await
                .ok();

            match ip_comparison::compare_ip_versions(
                &self.cfg.base_url,
                &self.cfg.user_agent,
                self.cfg.interface.as_deref(),
                self.cfg.resolved_bind_ip,
                self.cfg.certificate_path.as_deref(),
                family,
                &cancel,
            )
            .await
            {
                Ok(comparison) => {
                    event_tx
                        .send(TestEvent::DiagnosticIpComparison {
                            comparison: comparison.clone(),
                        })
                        .await
                        .ok();
                    ip_comparison_result = Some(comparison);
                }
                Err(e) => {
                    event_tx
                        .send(TestEvent::Info {
                            message: format!("IP comparison failed: {}", e),
                        })
                        .await
                        .ok();
                }
            }
        }

        // Traceroute
        if self.cfg.traceroute && !cancel.load(Ordering::Relaxed) {
            if let Some(hostname) = dns::extract_hostname(&self.cfg.base_url) {
                event_tx
                    .send(TestEvent::Info {
                        message: format!(
                            "Running traceroute to {} (max {} hops)...",
                            hostname, self.cfg.traceroute_max_hops
                        ),
                    })
                    .await
                    .ok();

                match traceroute::run_traceroute(
                    &hostname,
                    self.cfg.traceroute_max_hops,
                    &event_tx,
                    self.cfg.resolved_bind_ip,
                    self.cfg.interface.as_deref(),
                    family,
                    cancel.clone(),
                )
                .await
                {
                    Ok(summary) => {
                        event_tx
                            .send(TestEvent::TracerouteComplete {
                                summary: summary.clone(),
                            })
                            .await
                            .ok();
                        traceroute_summary = Some(summary);
                    }
                    Err(e) => {
                        event_tx
                            .send(TestEvent::Info {
                                message: format!("Traceroute failed: {}", e),
                            })
                            .await
                            .ok();
                    }
                }
            }
        }

        event_tx
            .send(TestEvent::PhaseStarted {
                phase: Phase::IdleLatency,
            })
            .await
            .ok();

        let idle_latency = latency::run_latency_probes(
            &client,
            Phase::IdleLatency,
            None,
            self.cfg.idle_latency_duration,
            self.cfg.probe_interval_ms,
            self.cfg.probe_timeout_ms,
            &event_tx,
            paused.clone(),
            cancel.clone(),
        )
        .await?;

        event_tx
            .send(TestEvent::PhaseStarted {
                phase: Phase::Download,
            })
            .await
            .ok();

        let (download, loaded_latency_download, download_rates) =
            throughput::run_download_with_loaded_latency(
                &client,
                &self.cfg,
                &event_tx,
                paused.clone(),
                cancel.clone(),
            )
            .await?;

        event_tx
            .send(TestEvent::PhaseStarted {
                phase: Phase::Upload,
            })
            .await
            .ok();

        // Prefetch DNS for STUN server during upload to eliminate delay before packet loss phase.
        // Collect *all* resolved addresses so the UDP probe can filter by bind-IP family
        // (binding to a v4 source IP and connecting to a v6 target fails with EAFNOSUPPORT).
        let stun_dns_handle = tokio::spawn(async move {
            tokio::net::lookup_host((
                crate::constants::UDP_PROBE_STUN_HOST,
                crate::constants::STUN_PORT,
            ))
            .await
            .map(|addrs| addrs.collect::<Vec<_>>())
            .unwrap_or_default()
        });

        let (upload, loaded_latency_upload, upload_rates) =
            throughput::run_upload_with_loaded_latency(
                &client,
                &self.cfg,
                &event_tx,
                paused,
                cancel.clone(),
            )
            .await?;
        // Note: PhaseStarted::PacketLoss is emitted from inside the upload function
        // the moment its tick loop ends, so the dashboard can switch immediately
        // without waiting for upload-task drain.

        let mut experimental_udp = None;
        let mut udp_error = None;

        let info = crate::model::TurnInfo {
            urls: vec![format!(
                "stun:{}:{}",
                crate::constants::UDP_PROBE_STUN_HOST,
                crate::constants::STUN_PORT
            )],
            username: None,
            credential: None,
        };

        // Use prefetched DNS if available (empty Vec means resolve inline)
        let pre_resolved: Vec<std::net::SocketAddr> = stun_dns_handle.await.unwrap_or_default();

        if !cancel.load(Ordering::Relaxed) {
            match turn_udp::run_udp_like_loss_probe(
                &info,
                &self.cfg,
                &event_tx,
                pre_resolved,
                family,
                &cancel,
            )
            .await
            {
                Ok(udp) => {
                    experimental_udp = Some(udp);
                }
                Err(e) => {
                    let msg = format!("UDP probe failed: {e:#}");
                    udp_error = Some(msg.clone());
                    event_tx.send(TestEvent::Info { message: msg }).await.ok();
                }
            }
        }

        event_tx
            .send(TestEvent::PhaseStarted {
                phase: Phase::Summary,
            })
            .await
            .ok();

        // Abort the control listener task before returning.
        // In Tokio, dropping a JoinHandle does NOT cancel the task - it continues running!
        // This was causing high CPU usage when idle because the task was still waiting
        // on control_rx.recv().await even after the test completed.
        control_handle.abort();
        // Don't await the aborted task - just let it be cleaned up

        Ok(RunResult {
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            timestamp_utc: time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| "now".into()),
            base_url: self.cfg.base_url.clone(),
            meas_id: self.cfg.meas_id.clone(),
            comments: self.cfg.comments.clone(),
            meta,
            server,
            idle_latency,
            download,
            upload,
            interfaces: interface_results(&self.cfg, download_rates, upload_rates),
            loaded_latency_download,
            loaded_latency_upload,
            turn: None,
            experimental_udp,
            udp_error,
            // Network information - will be populated by TUI when available
            ip: None,
            colo: None,
            asn: None,
            as_org: None,
            interface_name: None,
            network_name: None,
            is_wireless: None,
            interface_mac: None,
            local_ipv4: None,
            local_ipv6: None,
            external_ipv4,
            external_ipv6,
            // Diagnostic results
            dns: dns_summary,
            tls: tls_summary,
            ip_comparison: ip_comparison_result,
            traceroute: traceroute_summary,
            connection_quality: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn interface_results_preserve_order_worker_counts_and_steady_rates() {
        let args = crate::cli::Cli::parse_from(["speed", "--concurrency", "5"]);
        let mut cfg = crate::cli::build_config(&args).unwrap();
        cfg.interface = Some("en9".into());
        cfg.additional_interfaces = vec!["en12".into(), "en0".into()];
        let mut result = crate::model::empty_run_result();
        result.download.mbps = 60.0;
        result.upload.mbps = 6.0;
        result.interfaces = interface_results(&cfg, vec![10., 20., 30.], vec![3., 2., 1.]);
        let lines = crate::event_format::format_result_summary(
            &result,
            &[(0., 99.)],
            &[(0., 99.)],
            &[],
            &[],
            &[],
        );
        assert!(lines[0].starts_with("Download: avg 60.00"));
        assert!(lines[1].starts_with("Upload:   avg 6.00"));
        assert_eq!(
            &lines[2..],
            [
                "en9: workers 2, download 10.00 Mbps, upload 3.00 Mbps",
                "en12: workers 2, download 20.00 Mbps, upload 2.00 Mbps",
                "en0: workers 1, download 30.00 Mbps, upload 1.00 Mbps",
            ]
        );
    }
}
