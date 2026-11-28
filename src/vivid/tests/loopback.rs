//! Small-record TCP acceptance and latency measurements against two authenticated Vivido roots.

use super::accept_loopback_tcp;
use std::net::{Ipv4Addr, TcpListener, TcpStream};

#[test]
fn accepted_tcp_control_stream_disables_nagle() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    assert!(accept_loopback_tcp(&listener).unwrap().nodelay().unwrap());
}

#[cfg(windows)]
#[test]
#[ignore = "measures authenticated queries on the native Windows presenter"]
fn windows_authenticated_tcp_surface_query_latency() {
    use super::{VividService, grid_surface, test_config, test_geometry};
    use std::sync::Arc;
    use std::time::Instant;

    let service = VividService::start_with_wake(test_geometry(), Arc::new(|_| {})).unwrap();
    assert!(service.control_endpoint().starts_with("tcp:127.0.0.1:"));
    let connect_owner = || {
        let mut producer = vivid_sdk::Session::connect(test_config(&service)).unwrap();
        let surface = grid_surface(&mut producer, 9);
        (producer, surface)
    };
    let (first, a) = connect_owner();
    let (peer, b) = connect_owner();
    let mut times = Vec::with_capacity(400);
    for _ in 0..200 {
        for (producer, surface) in [(&first, &a), (&peer, &b)] {
            let start = Instant::now();
            producer.query_surface(surface).unwrap();
            times.push(start.elapsed().as_micros());
        }
    }
    first.close().unwrap();
    peer.query_surface(&b).unwrap();
    peer.close().unwrap();
    times.sort_unstable();
    eprintln!(
        "Windows TCP authenticated queries={} p50={}us p95={}us max={}us",
        times.len(),
        times[199],
        times[379],
        times[399]
    );
}

#[cfg(unix)]
#[test]
#[ignore = "measures loopback TCP transport to the native Unix Vivido presenter"]
fn authenticated_tcp_surface_query_latency() {
    use super::{VividService, grid_surface, test_config, test_geometry};
    use std::net::Shutdown;
    use std::os::unix::{fs::PermissionsExt as _, net::UnixStream};
    use std::sync::Arc;
    use std::time::Instant;
    use std::{fs, io, thread};
    for nodelay in [false, true] {
        let service = VividService::start_with_wake(test_geometry(), Arc::new(|_| {})).unwrap();
        let socket = service.control_endpoint().strip_prefix("unix:").unwrap().to_owned();
        let path = std::path::Path::new(&socket);
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = format!("tcp:{}", listener.local_addr().unwrap());
        thread::scope(|scope| {
            scope.spawn(move || {
                for _ in 0..2 {
                    let mut tcp = accept_loopback_tcp(&listener).unwrap();
                    assert!(tcp.nodelay().unwrap());
                    tcp.set_nodelay(nodelay).unwrap();
                    let mut local = UnixStream::connect(&socket).unwrap();
                    let mut upstream = local.try_clone().unwrap();
                    let mut inbound = tcp.try_clone().unwrap();
                    scope.spawn(move || {
                        let _ = io::copy(&mut inbound, &mut upstream);
                        let _ = upstream.shutdown(Shutdown::Write);
                    });
                    scope.spawn(move || {
                        let _ = io::copy(&mut local, &mut tcp);
                        let _ = tcp.shutdown(Shutdown::Write);
                    });
                }
            });
            let connect_owner = || {
                let mut config = test_config(&service);
                config.endpoint_control = Some(endpoint.clone());
                let mut producer = vivid_sdk::Session::connect(config).unwrap();
                let surface = grid_surface(&mut producer, 9);
                (producer, surface)
            };
            let (first, a) = connect_owner();
            let (peer, b) = connect_owner();
            let mut times = Vec::with_capacity(400);
            for _ in 0..200 {
                for (producer, surface) in [(&first, &a), (&peer, &b)] {
                    let start = Instant::now();
                    producer.query_surface(surface).unwrap();
                    times.push(start.elapsed().as_micros());
                }
            }
            first.close().unwrap();
            peer.query_surface(&b).unwrap();
            peer.close().unwrap();
            times.sort_unstable();
            eprintln!(
                "TCP_NODELAY={nodelay} authenticated queries={} p50={}us p95={}us max={}us",
                times.len(),
                times[199],
                times[379],
                times[399]
            );
        });
    }
}
