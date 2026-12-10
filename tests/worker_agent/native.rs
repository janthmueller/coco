use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use super::*;

#[test]
#[ignore = "requires isolated user systemd and an explicitly selected Codex 0.171.0 or 0.175.0 executable; no model"]
fn native_worker_is_reconciled_after_link_loss_and_stopped() -> Result<()> {
    if std::env::var("COCO_RUN_WORKER_AGENT_PROOF").as_deref() != Ok("1") {
        return Ok(());
    }
    let native = std::env::var_os("COCO_REAL_CODEX_BINARY")
        .context("select an exact local Codex fixture")?;
    let mut fixture = Fixture::with_native(Some(PathBuf::from(native)))?;
    let version = match std::env::var("COCO_REAL_CODEX_VERSION").as_deref() {
        Err(_) | Ok("0.171.0") => "0.171.0",
        Ok("0.175.0") => "0.175.0",
        Ok(_) => anyhow::bail!("select Codex 0.171.0 or 0.175.0"),
    };
    let output = Command::new(&fixture.codex).arg("--version").output()?;
    ensure!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).trim() == format!("codex-cli {version}"),
        "wrong native worker executable"
    );
    fixture.codex_version = (version == "0.175.0").then_some(version);
    let attempt = fixture.attempt();
    let reserve = fixture.reserve(&attempt, "ab")?;
    ensure!(fixture.ok(&reserve)?["phase"] == "reserved");
    let stop = json!({"type":"stop","attempt":attempt});
    let result = exercise(&mut fixture, &attempt, &stop);
    // The control stop only addresses this fixture's exact persisted attempt.
    let cleanup = fixture.ok(&stop);
    ensure!(
        cleanup?["phase"] == "stopped",
        "native test unit did not stop"
    );
    result
}

fn exercise(fixture: &mut Fixture, attempt: &Value, stop: &Value) -> Result<()> {
    let start = json!({"type":"start","attempt":attempt});
    fixture.lose(&start)?;
    let inspect = json!({"type":"inspect","attempt":attempt});
    let port = wait_port(fixture, &inspect)?;

    // Simulate a Home update or rollback after losing the original Start
    // reply. A mismatched Home must not learn a ready endpoint to attach to.
    let version = fixture.codex_version;
    fixture.codex_version = version.is_none().then_some("0.175.0");
    let wrong = fixture.raw(&inspect, false, fixture.worker);
    fixture.codex_version = version;
    ensure!(wrong?["outcome"]["Err"] == "codexVersionMismatch");
    ensure!(fixture.ok(&inspect)?["port"] == json!(port));
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut connection = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    connection.set_read_timeout(Some(Duration::from_secs(1)))?;
    connection
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut answer = String::new();
    connection.take(1024).read_to_string(&mut answer)?;
    ensure!(
        answer.starts_with("HTTP/1.1 200"),
        "native executor not ready"
    );
    verify_native_bridge(fixture, attempt)?;
    ensure!(
        fixture.ok(&start)?["port"] == json!(port),
        "duplicate launch"
    );
    fixture.lose(stop)?;
    ensure!(fixture.ok(&inspect)?["phase"] == "stopped");
    ensure!(
        TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_err(),
        "native executor remained connectable after stop"
    );
    ensure!(
        fixture.ok(&start)?["phase"] == "stopped",
        "stale start revived native executor"
    );
    Ok(())
}

fn verify_native_bridge(fixture: &Fixture, attempt: &Value) -> Result<()> {
    let mut child = fixture
        .command(false)
        .args(["--worker-mode", "bridge"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().context("bridge request pipe missing")?;
    let mut output = BufReader::new(
        child
            .stdout
            .take()
            .context("bridge response pipe missing")?,
    );
    let id = Uuid::new_v4();
    writeln!(input, "{}", json!({"version":1,"id":id,"attempt":attempt}))?;
    let mut greeting = String::new();
    output.read_line(&mut greeting)?;
    let reply: Value = serde_json::from_str(&greeting)?;
    ensure!(reply["id"] == json!(id) && reply["worker"] == json!(fixture.worker));
    ensure!(reply["outcome"]["Ok"]["type"] == "bridgeReady");
    input.write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    // Leave the client-writing half open until the HTTP response starts, as
    // the native client does. Early HTTP half-close is not guaranteed by Codex.
    let mut status = String::new();
    output.read_line(&mut status)?;
    drop(input);
    let mut remainder = Vec::new();
    output.take(1024).read_to_end(&mut remainder)?;
    ensure!(
        child.wait()?.success() && status.starts_with("HTTP/1.1 200"),
        "worker bridge did not reach the exact native executor"
    );
    Ok(())
}

fn wait_port(fixture: &Fixture, inspect: &Value) -> Result<u16> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(port) = fixture.ok(inspect)?["port"].as_u64() {
            return Ok(port.try_into()?);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    anyhow::bail!("worker did not report a live native endpoint")
}
