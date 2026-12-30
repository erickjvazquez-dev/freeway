//! Plain TCP from outside to a service that does not speak HTTP, such as a
//! database: a port of its own on the server, forwarded to the service's
//! live production deployment.

use super::AppState;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// The address a service's public port is opened on: where the proxy
/// listens, with that port.
pub fn address(proxy_addr: &str, port: u16) -> String {
    let host = proxy_addr
        .rsplit_once(':')
        .map(|(host, _)| host)
        .filter(|host| !host.is_empty())
        .unwrap_or("127.0.0.1");
    format!("{host}:{port}")
}

/// Where connections to a service's public port go: the local port of its
/// live deployment in production, if it has one.
pub fn target(st: &AppState, service_id: &str) -> Option<u16> {
    let svc = st.db.service(service_id).ok()??;
    let env = st.db.environment(&svc.project_id, "production").ok()??;
    let recent = st.db.deployments(&svc.id, &env.id, 20).ok()?;
    recent.into_iter().find(|d| d.status == "active")?.host_port
}

/// Take connections on a service's public port and pass each to the service.
/// A connection made while the service is not running is closed at once.
async fn serve(st: Arc<AppState>, listener: TcpListener, service_id: String) {
    loop {
        let Ok((mut from, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let (st, service_id) = (st.clone(), service_id.clone());
        tokio::spawn(async move {
            let Some(port) = target(&st, &service_id) else {
                return;
            };
            let Ok(mut to) = TcpStream::connect(("127.0.0.1", port)).await else {
                return;
            };
            let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
        });
    }
}

/// The public ports that are open, and those that could not be opened.
#[derive(Default)]
pub struct Open {
    serving: HashMap<u16, (String, JoinHandle<()>)>,
    refused: HashSet<u16>,
}

impl Open {
    pub fn ports(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self.serving.keys().copied().collect();
        ports.sort_unstable();
        ports
    }
}

/// Open the ports the services ask for and close those no longer asked for.
/// Connections already made stay until either side ends them.
pub async fn settle(st: &Arc<AppState>, open: &mut Open) {
    let wanted: HashMap<u16, String> = st.db.tcp_ports().unwrap_or_default().into_iter().collect();
    open.serving.retain(|port, (service_id, task)| {
        let keep = wanted.get(port) == Some(service_id) && !task.is_finished();
        if !keep {
            task.abort();
        }
        keep
    });
    open.refused.retain(|port| wanted.contains_key(port));
    for (port, service_id) in wanted {
        if open.serving.contains_key(&port) {
            continue;
        }
        match TcpListener::bind(address(&st.cfg.proxy_addr, port)).await {
            Ok(listener) => {
                open.refused.remove(&port);
                let task = tokio::spawn(serve(st.clone(), listener, service_id.clone()));
                open.serving.insert(port, (service_id, task));
            }
            // Said once, and tried again each time round.
            Err(e) => {
                if open.refused.insert(port) {
                    crate::warn!("freeway: could not open port {port} for a service: {e}");
                }
            }
        }
    }
}

pub async fn run_forever(st: Arc<AppState>) {
    let mut open = Open::default();
    loop {
        settle(&st, &mut open).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_port_is_opened_where_the_proxy_listens() {
        assert_eq!(address("0.0.0.0:80", 5432), "0.0.0.0:5432");
        assert_eq!(address("127.0.0.1:18080", 6379), "127.0.0.1:6379");
        assert_eq!(address("[::]:80", 6379), "[::]:6379");
        assert_eq!(address("nonsense", 6379), "127.0.0.1:6379");
        assert_eq!(address(":80", 6379), "127.0.0.1:6379");
    }
}
