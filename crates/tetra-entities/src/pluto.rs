//! Reboot the station's ADALM-Pluto SDRs over SSH.
//!
//! A Pluto whose receive stream stalls ("recoverable RX Timeout" once a second) only recovers
//! after a reboot of the Pluto itself; restarting the service does not help. The dashboard's power
//! menu and the Brew server (Fleet Control `pluto-reboot-v1`) can therefore reboot one or several
//! Plutos: the station logs in with SSH (`[pluto] ssh_user` / `ssh_password`, factory login
//! `root` / `analog`), runs `reboot`, waits until the Pluto answers again and then restarts the
//! service so the radio stack opens a fresh stream.
//!
//! Only addresses taken from the config's SDR `device` strings (`driver=plutosdr,uri=ip:<host>`)
//! are ever used, never an address from the request. The password goes to `ssh` through a
//! short-lived `SSH_ASKPASS` helper and the environment, never on a command line.

use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tetra_config::bluestation::{CfgPluto, SoapyDriverFamily, StackConfig};

/// One Pluto of the config.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PlutoSdr {
    /// Host name or address from `uri=ip:<host>`.
    pub host: String,
    /// Cell ids on this Pluto (several with multi-cell on one SDR).
    pub cells: Vec<u8>,
}

/// Port of the IIO daemon on the Pluto: it answers again once the Pluto has booted.
pub const IIOD_PORT: u16 = 30431;
/// How long a reboot may take before the service is restarted anyway.
const BACK_TIMEOUT: Duration = Duration::from_secs(150);
/// Time for the Pluto to go down after `reboot` before it is polled.
const DOWN_DELAY: Duration = Duration::from_secs(8);
/// How long after [`DOWN_DELAY`] a Pluto may still answer before it is taken as gone down.
const DOWN_TIMEOUT: Duration = Duration::from_secs(25);
/// Time for the IIO daemon to settle after it answers.
const SETTLE: Duration = Duration::from_secs(5);
/// Longest time one SSH login with `reboot` may take.
const SSH_TIMEOUT: Duration = Duration::from_secs(20);

/// A reboot (and the service restart after it) is running.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// The host of a Pluto `device` string: `uri=ip:<host>` (an optional `:<port>` of the IIO
/// daemon is dropped). `None` for other SDRs and for a Pluto on USB (no address to log in to).
pub fn host_of(device: &str) -> Option<String> {
    if SoapyDriverFamily::from_device_arg(Some(device)) != SoapyDriverFamily::Pluto {
        return None;
    }
    let uri = device.split(',').map(str::trim).find_map(|kv| kv.strip_prefix("uri="))?;
    let rest = uri.trim().strip_prefix("ip:")?.trim();
    let host = if let Some(v6) = rest.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else if rest.matches(':').count() == 1 {
        rest.split(':').next().unwrap_or("")
    } else {
        rest
    };
    valid_host(host).then(|| host.to_string())
}

/// A plain host name or address: no spaces, options or shell characters.
fn valid_host(h: &str) -> bool {
    !h.is_empty() && h.len() <= 253 && !h.starts_with('-') && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'))
}

/// The Plutos of the config with their cells, one entry per address.
pub fn plutos(cfg: &StackConfig) -> Vec<PlutoSdr> {
    let mut out: Vec<PlutoSdr> = Vec::new();
    for (id, _, soapy) in cfg.cells() {
        let Some(host) = soapy.and_then(|s| s.device.as_deref()).and_then(host_of) else { continue };
        match out.iter_mut().find(|p| p.host == host) {
            Some(p) => p.cells.push(id.0),
            None => out.push(PlutoSdr { host, cells: vec![id.0] }),
        }
    }
    out
}

/// The hosts to reboot: the requested ones that are in the config (all of the config's for an
/// empty request). Unknown hosts are returned apart and never contacted.
pub fn select(cfg: &StackConfig, requested: &[String]) -> (Vec<String>, Vec<String>) {
    let known: Vec<String> = plutos(cfg).into_iter().map(|p| p.host).collect();
    if requested.is_empty() {
        return (known, Vec::new());
    }
    let mut ok = Vec::new();
    let mut unknown = Vec::new();
    for h in requested {
        let h = h.trim().to_string();
        if known.contains(&h) {
            if !ok.contains(&h) {
                ok.push(h);
            }
        } else {
            unknown.push(h);
        }
    }
    (ok, unknown)
}

/// Outcome for one Pluto.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RebootResult {
    pub host: String,
    pub ok: bool,
    /// Short English text (the error when `ok` is false).
    pub message: String,
}

/// Why nothing was started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The config has none of the requested Plutos.
    NoPluto,
    /// A reboot is already running.
    Busy,
}

/// Reboot `hosts` (already checked against the config with [`select`]) in parallel and wait for
/// the SSH logins. When at least one Pluto took the reboot, a background thread waits until those
/// answer again and restarts the service (`restart_service`), unless the stack is suspended.
pub fn reboot(hosts: &[String], login: &CfgPluto, restart_service: bool) -> Result<Vec<RebootResult>, Refused> {
    if hosts.is_empty() {
        return Err(Refused::NoPluto);
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Err(Refused::Busy);
    }
    let workers: Vec<_> = hosts
        .iter()
        .map(|h| {
            let (h, login) = (h.clone(), login.clone());
            std::thread::spawn(move || {
                let r = ssh_reboot(&h, &login);
                RebootResult { ok: r.is_ok(), message: r.err().unwrap_or_else(|| "reboot started".to_string()), host: h }
            })
        })
        .collect();
    let results: Vec<RebootResult> = workers
        .into_iter()
        .zip(hosts)
        .map(|(w, h)| w.join().unwrap_or_else(|_| RebootResult { host: h.clone(), ok: false, message: "internal error".into() }))
        .collect();
    for r in &results {
        if r.ok {
            tracing::warn!("Pluto {}: reboot started over SSH", r.host);
        } else {
            tracing::warn!("Pluto {}: reboot failed: {}", r.host, r.message);
        }
    }
    let rebooted: Vec<String> = results.iter().filter(|r| r.ok).map(|r| r.host.clone()).collect();
    if rebooted.is_empty() {
        RUNNING.store(false, Ordering::SeqCst);
        return Ok(results);
    }
    let _ = std::thread::Builder::new().name("pluto-reboot-wait".into()).spawn(move || {
        std::thread::sleep(DOWN_DELAY);
        // Do not take a Pluto that is still shutting down for one that is back.
        let down_by = Instant::now() + DOWN_TIMEOUT;
        for h in &rebooted {
            if !wait_down(h, down_by) {
                tracing::warn!("Pluto {h}: still answers {} s after the reboot command", (DOWN_DELAY + DOWN_TIMEOUT).as_secs());
            }
        }
        let deadline = Instant::now() + BACK_TIMEOUT;
        for h in &rebooted {
            if wait_back(h, deadline) {
                tracing::info!("Pluto {h}: answers again after the reboot");
            } else {
                tracing::warn!("Pluto {h}: did not answer within {} s after the reboot", BACK_TIMEOUT.as_secs());
            }
        }
        std::thread::sleep(SETTLE);
        if restart_service && !crate::service_control::is_standby() {
            tracing::warn!("Pluto reboot done: restarting the service to open the SDR again");
            crate::service_control::schedule_service_action(crate::service_control::ServiceAction::Restart, Duration::from_millis(300));
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
    Ok(results)
}

/// Is a Pluto reboot (with the wait for it) running?
pub fn running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

/// Does the IIO daemon of `host` accept a connection now?
fn answers(host: &str) -> bool {
    (host, IIOD_PORT).to_socket_addrs().map(|mut a| a.any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_ok())).unwrap_or(false)
}

/// Poll until the IIO daemon of `host` stops answering or `deadline` passes.
fn wait_down(host: &str, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if !answers(host) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    false
}

/// Poll the IIO daemon of `host` until it accepts a connection or `deadline` passes.
fn wait_back(host: &str, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if answers(host) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    false
}

/// `ssh` options: no prompts, no host key bookkeeping (a Pluto makes a new host key with each
/// firmware), password login only, and the older algorithms of the Pluto's dropbear.
fn ssh_args(host: &str, user: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-o", "StrictHostKeyChecking=no",
        "-o", "UserKnownHostsFile=/dev/null",
        "-o", "GlobalKnownHostsFile=/dev/null",
        "-o", "LogLevel=ERROR",
        "-o", "ConnectTimeout=6",
        "-o", "ServerAliveInterval=3",
        "-o", "ServerAliveCountMax=2",
        "-o", "NumberOfPasswordPrompts=1",
        "-o", "PubkeyAuthentication=no",
        "-o", "PreferredAuthentications=password,keyboard-interactive",
        "-o", "HostKeyAlgorithms=+ssh-rsa",
        "-T",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push(format!("{user}@{host}"));
    // `reboot` returns at once on the Pluto's busybox; exit 0 so a dropped link reads as done.
    a.push("reboot; exit 0".to_string());
    a
}

/// Remove the askpass helper when done.
struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Log in to `host` and run `reboot`.
fn ssh_reboot(host: &str, login: &CfgPluto) -> Result<(), String> {
    if !valid_host(host) {
        return Err("invalid address".into());
    }
    let user = login.ssh_user.trim();
    if user.is_empty() || !user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return Err("invalid SSH user".into());
    }
    // The helper prints the password from the environment; it holds no secret itself.
    let helper = TempFile(std::env::temp_dir().join(format!("bost-pluto-askpass-{}-{}", std::process::id(), host.replace([':', '.'], "_"))));
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o700).open(&helper.0).map_err(|e| format!("askpass helper: {e}"))?;
        std::io::Write::write_all(&mut f, b"#!/bin/sh\nprintf '%s\\n' \"$BOST_PLUTO_PW\"\n").map_err(|e| format!("askpass helper: {e}"))?;
    }
    let mut child = match Command::new("ssh")
        .args(ssh_args(host, user))
        .env("SSH_ASKPASS", &helper.0)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()))
        .env("BOST_PLUTO_PW", &login.ssh_password)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("ssh is not installed on the station (apt install openssh-client)".into()),
        Err(e) => return Err(format!("ssh: {e}")),
    };
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() > SSH_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("no answer (timeout)".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("ssh: {e}")),
        }
    };
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    judge(status.code(), &err)
}

/// Outcome of the `ssh` run: exit 0 = done; a link that drops while the Pluto goes down (255
/// without a login or connect error) counts as done too.
fn judge(code: Option<i32>, stderr: &str) -> Result<(), String> {
    if code == Some(0) {
        return Ok(());
    }
    let low = stderr.to_ascii_lowercase();
    let reason = if low.contains("permission denied") {
        Some("login refused (check [pluto] ssh_user / ssh_password)")
    } else if low.contains("connection refused") {
        Some("SSH connection refused")
    } else if low.contains("timed out") || low.contains("no route") || low.contains("unreachable") {
        Some("not reachable")
    } else if low.contains("could not resolve") || low.contains("name or service not known") {
        Some("host name not found")
    } else {
        None
    };
    match (code, reason) {
        (_, Some(r)) => Err(r.to_string()),
        (Some(255), None) if low.contains("closed") || low.trim().is_empty() => Ok(()),
        _ => Err(stderr.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().chars().take(160).collect()).unwrap_or_else(|| format!("ssh exited with {code:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetra_config::bluestation::parsing;

    #[test]
    fn host_from_the_device_string() {
        assert_eq!(host_of("driver=plutosdr,uri=ip:192.168.0.29").as_deref(), Some("192.168.0.29"));
        assert_eq!(host_of("driver=plutosdr, uri=ip:pluto.local ,direct=1").as_deref(), Some("pluto.local"));
        assert_eq!(host_of("driver=plutosdr,uri=ip:192.168.2.1:30431").as_deref(), Some("192.168.2.1"));
        assert_eq!(host_of("driver=plutosdr,uri=ip:[fe80::1]:30431").as_deref(), Some("fe80::1"));
        assert_eq!(host_of("driver=plutosdr,uri=usb:1.4.5"), None, "USB: no address");
        assert_eq!(host_of("driver=plutosdr"), None);
        assert_eq!(host_of("driver=sx,uri=ip:192.168.0.29"), None, "not a Pluto");
        assert_eq!(host_of("driver=plutosdr,uri=ip:-oProxyCommand=x"), None, "no ssh options");
        assert_eq!(host_of("driver=plutosdr,uri=ip:a;reboot"), None, "no shell characters");
    }

    const BASE: &str = "config_version = \"0.6\"\nstack_mode = \"Bs\"\n[phy_io]\nbackend = \"None\"\n[phy_io.soapysdr]\ndevice = \"driver=plutosdr,uri=ip:192.168.0.29\"\ntx_freq = 438025000.0\nrx_freq = 428025000.0\n[net_info]\nmcc = 901\nmnc = 9999\n[cell_info]\nmain_carrier = 1521\nfreq_band = 4\nfreq_offset = 0\nduplex_spacing = 4\nreverse_operation = false\nlocation_area = 1\ncolour_code = 1\n";

    fn cfg(extra: &str) -> StackConfig {
        parsing::from_toml_str(&format!("{BASE}{extra}")).expect("test config parses")
    }

    #[test]
    fn plutos_of_the_config() {
        let c = cfg("");
        assert_eq!(plutos(&c), vec![PlutoSdr { host: "192.168.0.29".into(), cells: vec![0] }]);
        assert_eq!((c.pluto.ssh_user.as_str(), c.pluto.ssh_password.as_str()), ("root", "analog"));
        let c = cfg("[pluto]\nssh_password = \"x1\"\n");
        assert_eq!(c.pluto.ssh_password, "x1");
        assert!(parsing::from_toml_str(&format!("{BASE}[pluto]\npassword = \"x\"\n")).is_err(), "typo refused");
    }

    #[test]
    fn only_configured_hosts_are_selected() {
        let c = cfg("");
        assert_eq!(select(&c, &[]), (vec!["192.168.0.29".to_string()], vec![]));
        assert_eq!(select(&c, &["192.168.0.29".into(), "192.168.0.29".into()]), (vec!["192.168.0.29".to_string()], vec![]));
        assert_eq!(select(&c, &["10.0.0.1".into()]), (vec![], vec!["10.0.0.1".to_string()]));
        assert_eq!(reboot(&[], &CfgPluto::default(), false).unwrap_err(), Refused::NoPluto);
    }

    #[test]
    fn ssh_outcomes() {
        assert!(judge(Some(0), "").is_ok());
        assert!(judge(Some(255), "Connection to 192.168.0.29 closed by remote host.").is_ok());
        assert!(judge(Some(255), "").is_ok());
        assert!(judge(Some(255), "root@192.168.0.29: Permission denied (password).").unwrap_err().contains("login refused"));
        assert!(judge(Some(255), "ssh: connect to host 10.0.0.9 port 22: Connection timed out").unwrap_err().contains("not reachable"));
        assert!(judge(Some(255), "ssh: connect to host x port 22: Connection refused").unwrap_err().contains("refused"));
        assert!(judge(Some(1), "something else").unwrap_err().contains("something else"));
    }

    #[test]
    fn password_never_on_the_command_line() {
        let a = ssh_args("192.168.0.29", "root");
        assert!(a.iter().all(|s| !s.contains("analog")));
        assert_eq!(a[a.len() - 2], "root@192.168.0.29");
    }

    /// Against a real SSH server: `PLUTO_TEST_HOST=127.0.0.1 PLUTO_TEST_USER=u PLUTO_TEST_PW=p
    /// cargo test -p tetra-entities --lib pluto::tests::real_ssh -- --ignored` (the server's
    /// `reboot` may be a stub). A wrong password must be refused.
    #[test]
    #[ignore]
    fn real_ssh() {
        let host = std::env::var("PLUTO_TEST_HOST").expect("PLUTO_TEST_HOST");
        let login = CfgPluto { ssh_user: std::env::var("PLUTO_TEST_USER").unwrap_or("root".into()), ssh_password: std::env::var("PLUTO_TEST_PW").unwrap_or("analog".into()) };
        ssh_reboot(&host, &login).expect("reboot over SSH");
        let wrong = CfgPluto { ssh_password: "wrong".into(), ..login };
        assert!(ssh_reboot(&host, &wrong).unwrap_err().contains("login refused"));
    }
}
