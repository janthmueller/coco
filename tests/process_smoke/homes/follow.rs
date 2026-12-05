use super::*;
use fixture::TestHome;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader, Lines};
use tokio::net::UnixListener;
use tokio::process::ChildStdout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_keeps_other_homes_live_and_recovers_after_a_restart() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left_root = directory.path().join("left");
    let left = TestHome::start(&left_root).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    left.create("fix/lab").await?;
    right.create("fix/other").await?;
    let mut follow = Follower::start(&client, &["status", "-af", "--state", "prepared"])?;
    follow.row("fix/lab").await?;
    follow.row("fix/other").await?;
    left.stop().await?;
    follow.line(|line| line == "Unavailable homes: lab").await?;
    let first_row = follow.line(|line| line.contains("fix/")).await?;
    assert!(first_row.contains("fix/other"), "stale row: {first_row}");
    right.create("fix/new").await?;
    follow.row("fix/new").await?;

    let left = TestHome::restart(&left_root).await?;
    follow.row("fix/lab").await?;
    follow.stop().await?;
    let observed = fs::read_to_string(&client.ssh_log)?;
    assert!(
        observed
            .lines()
            .filter(|line| *line == "-T lab-home")
            .count()
            >= 2,
        "{observed}"
    );
    assert_single_session(&client, "other-home")?;
    left.stop().await?;
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_displays_healthy_home_and_stops_while_another_read_is_stalled() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let left = TestPaths::new(&directory.path().join("left"));
    fs::create_dir_all(&left.home)?;
    fs::create_dir_all(left.socket.parent().unwrap())?;
    let listener = UnixListener::bind(&left.socket)?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    right.create("fix/ready").await?;
    let client = Client::pair(directory.path(), &left, &right.paths).await?;
    let mut follow = Follower::start(&client, &["status", "-f"])?;
    let (mut stalled, _) = timeout(PROCESS_TIMEOUT, listener.accept()).await??;

    // Hold the read open without replying. The healthy frame and Ctrl+C
    // must both work before the stalled sample's own deadline.
    timeout(Duration::from_secs(5), follow.row("fix/ready")).await??;
    follow.stop().await?;
    let mut request = Vec::new();
    timeout(Duration::from_secs(5), stalled.read_to_end(&mut request)).await??;
    assert_eq!(
        serde_json::from_slice::<Value>(&request)?["method"],
        "workspace.list"
    );
    assert_single_session(&client, "other-home")?;
    right.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires disposable OpenSSH sshd, ssh and ssh-keygen"]
async fn openssh_follow_keeps_one_connection_until_ctrl_c() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = TestHome::start(&directory.path().join("home")).await?;
    home.create("fix/initial").await?;
    let client = Client::new(directory.path(), &home.paths, true).await?;
    let mut follow = Follower::start(&client, &["status", "-f"])?;
    follow
        .line(|line| line == "Unavailable homes: offline")
        .await?;
    follow.row("fix/initial").await?;
    // No repeated snapshot should be printed to a pipe if nothing changed.
    assert!(
        timeout(Duration::from_millis(1_500), follow.lines.next_line())
            .await
            .is_err()
    );
    home.create("fix/second").await?;
    follow.row("fix/second").await?;
    follow.stop().await?;
    assert_single_session(&client, "lab-home")?;
    let mut named = Follower::start(&client, &["status", "fix/initial", "-f"])?;
    named.line(|line| line.starts_with("Home: lab · ")).await?;
    named.row("fix/initial").await?;
    sleep(Duration::from_millis(1_500)).await;
    named.stop().await?;
    // One catalog request and one durable named watch in addition to the
    // single overview connection above.
    let log = fs::read_to_string(&client.ssh_log)?;
    assert_eq!(
        log.lines().filter(|line| *line == "-T lab-home").count(),
        3,
        "{log}"
    );
    home.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_follow_does_not_switch_to_a_duplicate_if_the_resolved_home_goes_away() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let left = TestHome::start(&directory.path().join("left")).await?;
    let right = TestHome::start(&directory.path().join("right")).await?;
    let client = Client::pair(directory.path(), &left.paths, &right.paths).await?;
    right.create("fix/watch").await?;
    let mut follow = Follower::start(&client, &["status", "fix/watch", "-f"])?;
    follow
        .line(|line| line.starts_with("Home: other · "))
        .await?;
    follow.row("fix/watch").await?;
    left.create("fix/watch").await?;
    right.stop().await?;
    let output = timeout(PROCESS_TIMEOUT, follow.child.wait_with_output()).await??;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("could not follow workspace on 'other'")
    );
    assert_single_session(&client, "lab-home")?;
    left.stop().await
}

fn assert_single_session(client: &Client, alias: &str) -> Result<()> {
    let observed = fs::read_to_string(&client.ssh_log)?;
    let destination = format!("-T {alias}");
    assert_eq!(
        observed.lines().filter(|line| *line == destination).count(),
        1,
        "{observed}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_runtime_follow_checks_capability_once_and_continues_without_it() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let home = TestHome::start(&directory.path().join("home")).await?;
    home.create("fix/before").await?;
    let client = Client::new(directory.path(), &home.paths, false).await?;
    client.lose_reply("__home-probe-v1")?;
    let mut follow = Follower::start(&client, &["--home", "lab", "status", "--runtime", "-f"])?;
    let header = follow.line(|line| line.contains("WORKSPACE")).await?;
    assert!(!header.contains("RUNTIME"), "{header}");
    follow.row("fix/before").await?;
    home.create("fix/after").await?;
    follow.row("fix/after").await?;
    assert_eq!(fs::read_to_string(&client.ssh_log)?.lines().count(), 2);
    // The scoped follower runs on the Home. Close its test daemon to end
    // that read-only SSH command without leaving a child in the fixture.
    home.stop().await?;
    assert!(
        !timeout(PROCESS_TIMEOUT, follow.child.wait())
            .await??
            .success()
    );
    Ok(())
}

struct Follower {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Follower {
    fn start(client: &Client, args: &[&str]) -> Result<Self> {
        let mut child = client.spawn_piped(args)?;
        let lines = BufReader::new(
            child
                .stdout
                .take()
                .context("expected piped follow output")?,
        )
        .lines();
        Ok(Self { child, lines })
    }

    async fn line(&mut self, matches: impl Fn(&str) -> bool) -> Result<String> {
        timeout(PROCESS_TIMEOUT, async {
            while let Some(line) = self.lines.next_line().await? {
                assert!(!line.contains('\u{1b}'), "pipe received terminal controls");
                if matches(&line) {
                    return Ok(line);
                }
            }
            bail!("follow exited before the expected frame")
        })
        .await
        .context("missing expected follow update")?
    }

    async fn row(&mut self, name: &str) -> Result<()> {
        self.line(|line| line.contains(name)).await?;
        Ok(())
    }

    async fn stop(self) -> Result<()> {
        interrupt(&self.child).await?;
        let output = timeout(Duration::from_secs(5), self.child.wait_with_output()).await??;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
