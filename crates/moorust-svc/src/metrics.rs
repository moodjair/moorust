//! Lightweight Prometheus `/metrics` and `/health` HTTP endpoint served by `svcd`.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use crate::service;

const DEFAULT_ADDR: &str = "0.0.0.0:9100";

fn read_uptime() -> f64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0)
}

fn read_loadavg() -> (f64, f64, f64) {
    let s = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut it = s.split_whitespace().filter_map(|v| v.parse::<f64>().ok());
    (
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
    )
}

fn read_mem_bytes() -> (u64, u64) {
    let s = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut total_kb = 0u64;
    let mut avail_kb = 0u64;
    for line in s.lines() {
        let mut it = line.split_whitespace();
        let key = it.next().unwrap_or("");
        let val: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => total_kb = val,
            "MemAvailable:" => avail_kb = val,
            _ => {}
        }
    }
    (total_kb * 1024, avail_kb * 1024)
}

fn read_net_dev() -> Vec<(String, u64, u64)> {
    let s = fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let mut out = Vec::new();
    for line in s.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let cols: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect();
        if cols.len() >= 9 {
            out.push((iface.trim().to_string(), cols[0], cols[8]));
        }
    }
    out
}

pub fn render_prometheus() -> String {
    let mut out = String::with_capacity(2048);

    let uptime = read_uptime();
    out.push_str("# TYPE moorust_uptime_seconds gauge\n");
    out.push_str(&format!("moorust_uptime_seconds {:.2}\n", uptime));

    let (l1, l5, l15) = read_loadavg();
    out.push_str("# TYPE moorust_load1 gauge\n");
    out.push_str(&format!("moorust_load1 {:.2}\n", l1));
    out.push_str("# TYPE moorust_load5 gauge\n");
    out.push_str(&format!("moorust_load5 {:.2}\n", l5));
    out.push_str("# TYPE moorust_load15 gauge\n");
    out.push_str(&format!("moorust_load15 {:.2}\n", l15));

    let (mem_tot, mem_avail) = read_mem_bytes();
    out.push_str("# TYPE moorust_memory_total_bytes gauge\n");
    out.push_str(&format!("moorust_memory_total_bytes {}\n", mem_tot));
    out.push_str("# TYPE moorust_memory_available_bytes gauge\n");
    out.push_str(&format!("moorust_memory_available_bytes {}\n", mem_avail));

    out.push_str("# TYPE moorust_net_rx_bytes_total counter\n");
    out.push_str("# TYPE moorust_net_tx_bytes_total counter\n");
    for (iface, rx, tx) in read_net_dev() {
        out.push_str(&format!("moorust_net_rx_bytes_total{{iface=\"{}\"}} {}\n", iface, rx));
        out.push_str(&format!("moorust_net_tx_bytes_total{{iface=\"{}\"}} {}\n", iface, tx));
    }

    let names = service::names();
    out.push_str("# TYPE moorust_service_up gauge\n");
    for name in names {
        let status = fs::read_to_string(service::run_path(&name, "status")).unwrap_or_default();
        let up = u8::from(status.starts_with("running"));
        out.push_str(&format!("moorust_service_up{{service=\"{}\"}} {}\n", name, up));
    }

    let router_up = u8::from(
        fs::read_to_string("/run/router.status")
            .is_ok_and(|s| s.trim() == "running"),
    );
    let leases = fs::read_to_string("/run/router.leases")
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);
    out.push_str("# TYPE moorust_router_up gauge\n");
    out.push_str(&format!("moorust_router_up {}\n", router_up));
    out.push_str("# TYPE moorust_dhcp_leases_active gauge\n");
    out.push_str(&format!("moorust_dhcp_leases_active {}\n", leases));

    out
}

fn handle(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 1024];
    let n = match stream.read(&mut buf) {
        Ok(n @ 1..) => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");

    let (status, ctype, body) = match path {
        "/metrics" => (
            "200 OK",
            "text/plain; version=0.0.4; charset=utf-8",
            render_prometheus(),
        ),
        "/health" | "/" => ("200 OK", "text/plain; charset=utf-8", "ok\n".to_string()),
        _ => ("404 Not Found", "text/plain; charset=utf-8", "not found\n".to_string()),
    };

    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        ctype,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
}

pub fn serve() {
    let addr = std::env::var("MOORUST_METRICS_ADDR").unwrap_or_else(|_| DEFAULT_ADDR.to_string());
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[svcd] metrics bind {}: {}", addr, e);
            return;
        }
    };
    for stream in listener.incoming().flatten() {
        thread::spawn(move || handle(stream));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prometheus_output_contains_core_metrics() {
        let out = render_prometheus();
        assert!(out.contains("moorust_uptime_seconds "));
        assert!(out.contains("moorust_memory_total_bytes "));
        assert!(out.contains("moorust_router_up "));
        assert!(out.contains("moorust_dhcp_leases_active "));
    }
}
