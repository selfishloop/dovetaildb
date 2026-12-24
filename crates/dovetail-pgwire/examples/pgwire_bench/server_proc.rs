use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::proc_metrics::{sample_process_metrics, ProcMetrics};

pub fn resolve_server_binary(override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return p.to_path_buf();
    }
    let exe_name = if cfg!(windows) {
        "dovetail-pgwire.exe"
    } else {
        "dovetail-pgwire"
    };
    if let Ok(cur) = std::env::current_exe() {
        // `target/release/examples/pgwire_bench.exe` -> `target/release/dovetail-pgwire.exe`
        if let Some(examples_dir) = cur.parent() {
            if let Some(profile_dir) = examples_dir.parent() {
                let candidate = profile_dir.join(exe_name);
                if candidate.exists() {
                    return candidate;
                }
            }
            let same_dir = examples_dir.join(exe_name);
            if same_dir.exists() {
                return same_dir;
            }
        }
    }
    PathBuf::from("target").join("release").join(exe_name)
}

#[allow(dead_code)]
pub fn pick_free_port() -> io::Result<u16> {
    pick_free_port_on("127.0.0.1")
}

pub fn pick_free_port_on(host: &str) -> io::Result<u16> {
    let l = TcpListener::bind(format!("{}:0", host))?;
    Ok(l.local_addr()?.port())
}

pub struct ServerProcess {
    child: Child,
    pub addr: SocketAddr,
    pub pid: u32,
    pub baseline_metrics: ProcMetrics,
}

impl ServerProcess {
    pub fn spawn(
        server_bin: &Path,
        db_path: &Path,
        extra_args: &[&str],
    ) -> io::Result<Self> {
        Self::spawn_with_env(server_bin, db_path, extra_args, &[])
    }

    pub fn spawn_with_env(
        server_bin: &Path,
        db_path: &Path,
        extra_args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<Self> {
        Self::spawn_on_host(server_bin, db_path, "127.0.0.1", extra_args, envs)
    }

    pub fn spawn_on_host(
        server_bin: &Path,
        db_path: &Path,
        host: &str,
        extra_args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<Self> {
        let port = pick_free_port_on(host)?;
        let addr: SocketAddr = format!("{}:{}", host, port).parse().unwrap();
        let mut cmd = Command::new(server_bin);
        cmd.arg(db_path)
            .arg("--host")
            .arg(host)
            .arg("--port")
            .arg(port.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        for a in extra_args {
            cmd.arg(a);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("Failed to spawn server '{}': {}", server_bin.display(), e),
            )
        })?;
        let pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("Server exited prematurely with status {}", status),
                ));
            }
            if TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Timed out waiting for dovetail-pgwire on {}", addr),
                ));
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        // Brief settle so initial probe connection closes cleanly before measuring idle baseline
        std::thread::sleep(Duration::from_millis(40));
        let baseline_metrics = sample_process_metrics(pid);

        Ok(Self {
            child,
            addr,
            pid,
            baseline_metrics,
        })
    }

    pub fn metrics(&self) -> ProcMetrics {
        sample_process_metrics(self.pid)
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
