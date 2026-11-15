//! Finding other DeskMesh devices on the local network with mDNS/DNS-SD.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::identity::DeviceId;
use crate::{NetError, Result};

const SERVICE: &str = "_deskmesh._udp.local.";

/// A device seen on the network.
#[derive(Debug, Clone)]
pub struct Found {
    pub id: DeviceId,
    pub name: String,
    pub os: String,
    pub addresses: Vec<SocketAddr>,
}

/// What discovery reports.
#[derive(Debug, Clone)]
pub enum DiscoveryEvent {
    Found(Found),
    /// A device found earlier has left the network or stopped running.
    Lost(DeviceId),
}

/// How often to check that devices found earlier are still there. A program
/// that was killed never says goodbye, and otherwise it would stay listed for
/// over an hour.
const CHECK_EVERY: Duration = Duration::from_secs(20);
/// How long a device has to answer such a check.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Advertises this device and reports others until dropped.
pub struct Discovery {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Discovery {
    pub fn start(
        id: DeviceId,
        name: &str,
        os: &str,
        port: u16,
        mut on_event: impl FnMut(DiscoveryEvent) + Send + 'static,
    ) -> Result<Self> {
        let daemon = ServiceDaemon::new().map_err(mdns_error)?;
        let hex = id.to_hex();
        let instance = format!("DeskMesh {}", &hex[..12]);
        let host = format!("deskmesh-{}.local.", hex[..12].to_lowercase());
        let version = deskmesh_proto::PROTOCOL_VERSION.to_string();
        let properties = [
            ("id", hex.as_str()),
            ("name", name),
            ("os", os),
            ("v", version.as_str()),
        ];
        let info = ServiceInfo::new(SERVICE, &instance, &host, "", port, &properties[..])
            .map_err(mdns_error)?
            .enable_addr_auto();
        let fullname = info.get_fullname().to_string();
        daemon.register(info).map_err(mdns_error)?;

        let events = daemon.browse(SERVICE).map_err(mdns_error)?;
        let checker = daemon.clone();
        std::thread::Builder::new()
            .name("deskmesh-discovery".into())
            .spawn(move || {
                let mut known: HashMap<String, DeviceId> = HashMap::new();
                let mut next_check = Instant::now() + CHECK_EVERY;
                loop {
                    let wait = next_check.saturating_duration_since(Instant::now());
                    match events.recv_timeout(wait) {
                        Ok(ServiceEvent::ServiceResolved(service)) => {
                            let Some(found_id) = service
                                .get_property_val_str("id")
                                .and_then(|h| DeviceId::try_from(h.to_string()).ok())
                            else {
                                continue;
                            };
                            if found_id == id {
                                continue;
                            }
                            let port = service.get_port();
                            let mut addresses: Vec<SocketAddr> = service
                                .get_addresses_v4()
                                .into_iter()
                                .filter(|ip| !ip.is_loopback())
                                .map(|ip| SocketAddr::new(IpAddr::V4(ip), port))
                                .collect();
                            if addresses.is_empty() {
                                continue;
                            }
                            addresses.sort();
                            known.insert(service.get_fullname().to_string(), found_id);
                            on_event(DiscoveryEvent::Found(Found {
                                id: found_id,
                                name: service
                                    .get_property_val_str("name")
                                    .unwrap_or("Unknown")
                                    .to_string(),
                                os: service.get_property_val_str("os").unwrap_or("").to_string(),
                                addresses,
                            }));
                        }
                        Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                            if let Some(lost) = known.remove(&fullname) {
                                on_event(DiscoveryEvent::Lost(lost));
                            }
                        }
                        Ok(_) => {}
                        Err(_) if events.is_disconnected() => return,
                        Err(_) => {}
                    }
                    if Instant::now() >= next_check {
                        for fullname in known.keys() {
                            let _ = checker.verify(fullname.clone(), ANSWER_WITHIN);
                        }
                        next_check = Instant::now() + CHECK_EVERY;
                    }
                }
            })
            .map_err(|e| NetError::Config(format!("could not start discovery: {e}")))?;
        Ok(Self { daemon, fullname })
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        // Says goodbye, so other computers drop this one from their lists now.
        if let Ok(done) = self.daemon.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_millis(500));
        }
        let _ = self.daemon.shutdown();
    }
}

fn mdns_error(e: mdns_sd::Error) -> NetError {
    NetError::Discovery(e.to_string())
}
