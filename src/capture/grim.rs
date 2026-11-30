//! Screen capture through the `grim` CLI (wlr-screencopy).

use super::{Frame, Rect};
use anyhow::{bail, Context, Result};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn run(args: &[&str]) -> Result<image::RgbaImage> {
    let out = Command::new("grim").args(args).arg("-t").arg("png").arg("-").output().context("failed to run `grim`; is it installed?")?;
    if !out.status.success() {
        bail!("grim failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let img = image::load_from_memory(&out.stdout).context("decoding grim output")?;
    Ok(img.to_rgba8())
}

/// Capture one named output at its native physical resolution.
pub fn capture_output(name: &str, scale: f64, cursor: bool) -> Result<Frame> {
    let mut args = vec!["-o", name];
    if cursor {
        args.push("-c");
    }
    Ok(Frame { image: run(&args)?, scale })
}

/// Capture a logical-coordinate region across outputs.
pub fn capture_region(rect: Rect, scale: f64, cursor: bool) -> Result<Frame> {
    let geom = rect.grim_geometry();
    let mut args = vec!["-g", geom.as_str()];
    if cursor {
        args.push("-c");
    }
    Ok(Frame { image: run(&args)?, scale })
}

/// Like [`capture_region`], but kills `grim` on timeout or cancel.
/// Scrolling capture always passes `cursor: false`.
pub fn capture_region_bounded(rect: Rect, scale: f64, cursor: bool, timeout: Duration, cancel: &AtomicBool) -> Result<Frame> {
    let geom = rect.grim_geometry();
    let mut args = vec!["-g".to_string(), geom];
    if cursor {
        args.push("-c".into());
    }
    args.extend(["-t".into(), "png".into(), "-".into()]);
    Ok(Frame { image: run_bounded(&args, timeout, cancel)?, scale })
}

fn run_bounded(args: &[String], timeout: Duration, cancel: &AtomicBool) -> Result<image::RgbaImage> {
    let mut child = Command::new("grim")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run `grim`; is it installed?")?;
    let mut stdout = child.stdout.take().context("grim stdout")?;
    let mut stderr = child.stderr.take().context("grim stderr")?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = stderr.read_to_end(&mut err);
        (out, err)
    });
    let start = std::time::Instant::now();
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            bail!("capture cancelled");
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                bail!("grim timed out");
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(err) => {
                let _ = child.kill();
                let _ = reader.join();
                return Err(err).context("waiting for grim");
            }
        }
    };
    let (out, err) = reader.join().map_err(|_| anyhow::anyhow!("grim reader failed"))?;
    if !status.success() {
        bail!("grim failed: {}", String::from_utf8_lossy(&err).trim());
    }
    let img = image::load_from_memory(&out).context("decoding grim output")?;
    Ok(img.to_rgba8())
}
