use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

#[derive(Debug, thiserror::Error)]
pub enum MdnsError {
    #[error("mDNS error: {0}")]
    Daemon(#[from] mdns_sd::Error),
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Service {
    pub service_type: String,
    pub protocol: String,
    pub subtype: Option<String>,
    pub name: String,
    pub port: u16,
    pub txt: Vec<(String, String)>,
}

impl Service {
    pub fn ravenna_session(name: impl Into<String>, port: u16) -> Self {
        Self {
            service_type: "rtsp".into(),
            protocol: "tcp".into(),
            subtype: Some("ravenna_session".into()),
            name: name.into(),
            port,
            txt: vec![],
        }
    }

    pub fn type_domain(&self) -> String {
        let base = format!("_{}._{}.local.", self.service_type, self.protocol);
        match &self.subtype {
            Some(subtype) => format!("_{subtype}._sub.{base}"),
            None => base,
        }
    }
}

pub struct Responder {
    daemon: ServiceDaemon,
    host: String,
    browsing: Mutex<Vec<String>>,
}

impl Responder {
    pub fn new() -> Result<Self, MdnsError> {
        Ok(Self {
            daemon: ServiceDaemon::new()?,
            browsing: Mutex::default(),
            host: format!("{}-opensoundcard-aes67.local.", hostname_label()),
        })
    }

    pub fn register(&self, service: &Service) -> Result<String, MdnsError> {
        let info = build_info(service, &self.host)?;
        let fullname = info.get_fullname().to_string();
        self.daemon.register(info)?;
        Ok(fullname)
    }

    pub fn unregister(&self, fullname: &str) -> Result<(), MdnsError> {
        self.daemon.unregister(fullname)?;
        Ok(())
    }

    pub fn browse(&self, service_type: &str) -> Result<Receiver<BrowseEvent>, MdnsError> {
        let raw = self.daemon.browse(service_type)?;
        self.browsing.lock().unwrap().push(service_type.to_owned());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for event in raw.iter() {
                let mapped = match event {
                    ServiceEvent::ServiceResolved(info) => {
                        Some(BrowseEvent::Found(DiscoveredService {
                            instance: instance_label(info.get_fullname()),
                            fullname: info.get_fullname().to_string(),
                            hosts: info.get_addresses_v4().into_iter().collect(),
                            port: info.get_port(),
                        }))
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        Some(BrowseEvent::Removed { fullname })
                    }
                    ServiceEvent::SearchStopped(_) => break,
                    _ => None,
                };
                if let Some(event) = mapped {
                    if tx.send(event).is_err() {
                        break;
                    }
                }
            }
        });
        Ok(rx)
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        for service_type in self.browsing.get_mut().unwrap() {
            let _ = self.daemon.stop_browse(service_type);
        }
        if let Ok(status) = self.daemon.shutdown() {
            let _ = status.recv_timeout(Duration::from_secs(1));
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DiscoveredService {
    pub instance: String,
    pub fullname: String,
    pub hosts: Vec<Ipv4Addr>,
    pub port: u16,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum BrowseEvent {
    Found(DiscoveredService),
    Removed { fullname: String },
}

fn build_info(service: &Service, host: &str) -> Result<ServiceInfo, mdns_sd::Error> {
    let service_type = service.type_domain();
    let props: Vec<(&str, &str)> = service
        .txt
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    Ok(ServiceInfo::new(
        &service_type,
        &service.name,
        host,
        (),
        service.port,
        &props[..],
    )?
    .enable_addr_auto())
}

fn instance_label(fullname: &str) -> String {
    let mut output = String::new();
    let mut chars = fullname.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(escaped) = chars.next() {
                    output.push(escaped);
                }
            }
            '.' => break,
            _ => output.push(ch),
        }
    }
    output
}

fn hostname_label() -> String {
    let mut buffer = [0 as libc::c_char; 256];
    if unsafe { libc::gethostname(buffer.as_mut_ptr(), buffer.len()) } != 0 {
        return "opensoundcard".into();
    }
    let raw = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy();
    let label: String = raw
        .split('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .collect();
    if label.is_empty() {
        "opensoundcard".into()
    } else {
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_responder_stops_daemon_and_idle_browse() {
        let responder = Responder::new().unwrap();
        let daemon = responder.daemon.clone();
        let events = responder.browse("_osc-test._tcp.local.").unwrap();
        drop(responder);
        assert_eq!(
            daemon
                .status()
                .unwrap()
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            mdns_sd::DaemonStatus::Shutdown
        );
        assert_eq!(
            events.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn ravenna_service_builds_subtype_domain() {
        let service = Service::ravenna_session("Line", 8554);
        assert_eq!(
            service.type_domain(),
            "_ravenna_session._sub._rtsp._tcp.local."
        );
    }

    #[test]
    fn instance_label_unescapes_first_label() {
        assert_eq!(
            instance_label("Stage\\ Left._rtsp._tcp.local."),
            "Stage Left"
        );
    }
}
