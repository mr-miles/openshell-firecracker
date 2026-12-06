// SPDX-License-Identifier: Apache-2.0

//! The sandbox metrics endpoint.
//!
//! Every sandbox the driver knows about, as server-sent events, on a loopback
//! listener of its own. `GET /v1/sandboxes/metrics` answers
//! `text/event-stream`. Each `metrics` event's data is one [`Snapshot`] as
//! JSON: the first as soon as there is a current reading, then one every
//! [`INTERVAL`]. Consumers filter for what they need.
//!
//! Readings are taken only while a client is connected; a client that
//! arrives after a pause waits for a fresh one instead of getting old figures.
//!
//! The listener is off unless configured, and accepts loopback addresses only:
//! it has no authentication, like the gateway's own local listener. Requests
//! whose `Host` is not a loopback name are refused, so a web page cannot read
//! the stream through DNS rebinding.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::future::BoxFuture;
use openshell_driver_vm::VmDriver;
use openshell_driver_vm::cli::ExtraService;
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

use crate::cgroup::Tree;
use crate::procfs::ProcessTable;
use crate::sample::{Measure, Sampler, Snapshot};

/// The endpoint's path.
pub const PATH: &str = "/v1/sandboxes/metrics";

/// Time between readings.
pub const INTERVAL: Duration = Duration::from_secs(2);

/// A reading older than this is not sent to a client that just connected.
const FRESH_FOR: Duration = Duration::from_secs(4);

/// Refuse anything but a loopback address.
///
/// The endpoint has no authentication.
pub fn check_bind(addr: SocketAddr) -> Result<(), String> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "the metrics listener has no authentication and binds to loopback addresses only, not {addr}"
        ))
    }
}

/// Bind `addr` for the metrics endpoint.
pub async fn bind(addr: SocketAddr) -> Result<TcpListener, String> {
    check_bind(addr)?;
    TcpListener::bind(addr)
        .await
        .map_err(|error| format!("bind the metrics listener on {addr}: {error}"))
}

/// How VM cgroups were set up, for the start-up log.
#[derive(Debug, Clone)]
pub enum Cgroups {
    /// VM cgroups live under this tree.
    Delegated(Tree),
    /// Turned off: CPU and memory come from `/proc`.
    Off,
    /// Turned on, but preparing failed (this is why): no CPU, memory or block
    /// I/O figures, and no fallback to `/proc`.
    Failed(String),
}

/// The service to run beside the driver.
///
/// It samples every [`INTERVAL`] while a client is connected and serves the
/// readings on `listener`.
pub fn service(listener: TcpListener, cgroups: Cgroups) -> ExtraService {
    Box::new(move |driver: VmDriver| -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let measure = match cgroups {
                Cgroups::Delegated(tree) => {
                    tracing::info!(vms = %tree.vms.display(), "sandbox VMs get cgroups of their own");
                    Measure::Cgroups(tree)
                }
                Cgroups::Off => {
                    tracing::info!("VM cgroups are off; CPU and memory figures come from /proc");
                    Measure::Processes
                }
                Cgroups::Failed(reason) => {
                    tracing::warn!(
                        %reason,
                        "VM cgroups could not be set up; sandbox metrics have no CPU, memory or block I/O figures"
                    );
                    Measure::Nothing
                }
            };
            if let Ok(addr) = listener.local_addr() {
                tracing::info!(address = %addr, path = PATH, "Serving sandbox metrics");
            }
            let port = listener.local_addr().map_or(0, |addr| addr.port());
            let (readings, latest) = watch::channel(Arc::new(Snapshot::default()));
            let wake = Arc::new(Notify::new());
            let app = router(latest, wake.clone(), port);
            let server = tokio::spawn(async move {
                if let Err(error) = axum::serve(listener, app).await {
                    tracing::error!(%error, "sandbox metrics server failed");
                }
            });
            sample_while_watched(&driver, &readings, &wake, measure).await;
            server.abort();
        })
    })
}

async fn sample_while_watched(
    driver: &VmDriver,
    readings: &watch::Sender<Arc<Snapshot>>,
    wake: &Notify,
    measure: Measure,
) {
    let ticks_per_second = rustix::param::clock_ticks_per_second();
    let mut sampler = Sampler::new(ticks_per_second, INTERVAL * 3, measure);
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // The router holds one receiver; each open stream holds another.
        if readings.receiver_count() <= 1 {
            wake.notified().await;
            interval.reset_immediately();
        }
        interval.tick().await;
        let views = driver.sandbox_views().await;
        let reading = tokio::task::spawn_blocking(move || {
            let now_ms = now_ms();
            let processes = if sampler.needs_processes(&views) {
                ProcessTable::read(Path::new("/proc")).unwrap_or_default()
            } else {
                ProcessTable::default()
            };
            let snapshot = sampler.sample(&views, &processes, Instant::now(), now_ms);
            (sampler, snapshot)
        })
        .await;
        match reading {
            Ok((returned, snapshot)) => {
                sampler = returned;
                readings.send_replace(Arc::new(snapshot));
            }
            Err(error) => {
                tracing::error!(%error, "sandbox metrics sampling failed");
                return;
            }
        }
    }
}

#[derive(Clone)]
struct Shared {
    latest: watch::Receiver<Arc<Snapshot>>,
    wake: Arc<Notify>,
    port: u16,
}

/// The endpoint's routes, serving readings from `latest`.
///
/// A new client wakes the sampler through `wake`. `port` is the listener's,
/// for the `Host` check.
pub fn router(latest: watch::Receiver<Arc<Snapshot>>, wake: Arc<Notify>, port: u16) -> Router {
    Router::new()
        .route(PATH, get(stream))
        .with_state(Shared { latest, wake, port })
}

async fn stream(State(shared): State<Shared>, headers: HeaderMap) -> Response {
    if !loopback_host(&headers, shared.port) {
        return (StatusCode::FORBIDDEN, "unexpected Host header").into_response();
    }
    shared.wake.notify_one();
    let events = futures::stream::unfold((shared.latest, true), |(mut latest, first)| async move {
        let current = first && is_fresh(&latest.borrow(), now_ms());
        if !current && latest.changed().await.is_err() {
            return None;
        }
        let snapshot = latest.borrow_and_update().clone();
        let data = serde_json::to_string(&*snapshot).unwrap_or_else(|_| "{}".to_string());
        let event = Event::default().event("metrics").data(data);
        Some((Ok::<_, Infallible>(event), (latest, false)))
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Whether `snapshot` is recent enough to send to a client that just came.
fn is_fresh(snapshot: &Snapshot, now_ms: u64) -> bool {
    snapshot.sampled_at_ms > 0
        && u128::from(now_ms.saturating_sub(snapshot.sampled_at_ms)) <= FRESH_FOR.as_millis()
}

/// Whether the request's `Host` names this listener by a loopback name.
fn loopback_host(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|name| host == *name || host == format!("{name}:{port}"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample::SandboxMetrics;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_loopback_addresses_may_be_bound() {
        assert!(check_bind("127.0.0.1:9600".parse().unwrap()).is_ok());
        assert!(check_bind("[::1]:9600".parse().unwrap()).is_ok());
        let error = check_bind("0.0.0.0:9600".parse().unwrap()).unwrap_err();
        assert!(error.contains("loopback"), "{error}");
        assert!(check_bind("192.168.1.5:9600".parse().unwrap()).is_err());
    }

    #[test]
    fn the_host_must_be_a_loopback_name_for_this_port() {
        let host = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, value.parse().unwrap());
            loopback_host(&headers, 9600)
        };
        assert!(host("127.0.0.1:9600"));
        assert!(host("LOCALHOST:9600"));
        assert!(host("[::1]:9600"));
        assert!(host("localhost"));
        assert!(!host("127.0.0.1:9601"));
        assert!(!host("evil.example:9600"));
        assert!(!loopback_host(&HeaderMap::new(), 9600));
    }

    #[test]
    fn only_a_recent_reading_is_fresh() {
        let at = |sampled_at_ms| Snapshot {
            sampled_at_ms,
            sandboxes: Vec::new(),
        };
        assert!(is_fresh(&at(10_000), 12_000));
        assert!(!is_fresh(&at(10_000), 20_000));
        assert!(!is_fresh(&Snapshot::default(), 1), "no reading yet");
    }

    async fn get(addr: SocketAddr, host: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET {PATH} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut received = Vec::new();
        let mut buffer = [0_u8; 4096];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let read = tokio::time::timeout_at(deadline, stream.read(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            if read == 0 {
                break;
            }
            received.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&received);
            if text.matches("event: metrics").count() >= 2 || text.starts_with("HTTP/1.1 403") {
                break;
            }
        }
        String::from_utf8_lossy(&received).into_owned()
    }

    fn reading(sampled_at_ms: u64, name: &str) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            sampled_at_ms,
            sandboxes: vec![SandboxMetrics {
                id: format!("{name}-id"),
                name: name.to_string(),
                state: "running".to_string(),
                ..SandboxMetrics::default()
            }],
        })
    }

    async fn serve(latest: watch::Receiver<Arc<Snapshot>>, wake: Arc<Notify>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(latest, wake, addr.port())).await });
        addr
    }

    #[tokio::test]
    async fn the_stream_sends_the_current_reading_then_each_new_one_and_wakes_the_sampler() {
        let (readings, latest) = watch::channel(reading(now_ms(), "first"));
        let wake = Arc::new(Notify::new());
        let addr = serve(latest, wake.clone()).await;

        let reader = tokio::spawn(async move { get(addr, &addr.to_string()).await });
        tokio::time::timeout(Duration::from_secs(5), wake.notified())
            .await
            .expect("a new client wakes the sampler");
        assert!(readings.receiver_count() > 1, "the open stream is counted");
        readings.send_replace(reading(now_ms(), "second"));
        let body = reader.await.unwrap();

        assert!(body.starts_with("HTTP/1.1 200"), "{body}");
        assert!(body.contains("text/event-stream"), "{body}");
        assert!(body.contains(r#""name":"first""#), "{body}");
        assert!(body.contains(r#""name":"second""#), "{body}");
    }

    #[tokio::test]
    async fn an_old_reading_is_not_sent_to_a_new_client() {
        let (readings, latest) = watch::channel(reading(1, "old"));
        let addr = serve(latest, Arc::new(Notify::new())).await;

        let reader = tokio::spawn(async move { get(addr, &addr.to_string()).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        readings.send_replace(reading(now_ms(), "fresh"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        readings.send_replace(reading(now_ms(), "fresher"));
        let body = reader.await.unwrap();

        assert!(!body.contains(r#""name":"old""#), "{body}");
        assert!(body.contains(r#""name":"fresh""#), "{body}");
    }

    #[tokio::test]
    async fn a_foreign_host_is_refused() {
        let (_readings, latest) = watch::channel(Arc::new(Snapshot::default()));
        let addr = serve(latest, Arc::new(Notify::new())).await;

        let body = get(addr, "attacker.example").await;
        assert!(body.starts_with("HTTP/1.1 403"), "{body}");
    }
}
