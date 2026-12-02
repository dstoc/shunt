//! Local Linux runner supervision. Each daemon owns a single execution tree.
//! A stop is verified only after the kernel reports no remaining children.

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::os::fd::AsFd;
    use std::time::Duration;

    use anyhow::{Context, Result, ensure};
    use rustix::io::Errno;
    use rustix::process::{self, Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, WaitOptions};

    pub fn enable() -> Result<()> {
        // A namespace init can adopt unrelated orphans. An exec'd daemon
        // could also inherit children that do not belong to our assignment.
        ensure!(
            process::getpid() != Pid::INIT,
            "run the local runner under a separate init process"
        );
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        ensure!(
            matches!(process::waitid(WaitId::All, options), Err(Errno::CHILD)),
            "runner needs exclusive ownership of its children"
        );
        process::set_child_subreaper(Some(Pid::INIT)).context("enable local child supervision")?;
        let handle = process::pidfd_open(process::getpid(), PidfdFlags::empty())
            .context("open Linux pidfd")?;
        ensure!(
            matches!(
                process::waitid(WaitId::PidFd(handle.as_fd()), options),
                Err(Errno::CHILD)
            ),
            "runner requires Linux waitid support for pidfds"
        );
        Ok(())
    }

    /// Call only after reaping the executor, while no other run can start.
    pub fn stop_descendants() -> Result<()> {
        let mut announced_hold = false;
        loop {
            match process::wait(WaitOptions::NOHANG) {
                Err(Errno::CHILD) => return Ok(()),
                Ok(Some(_)) | Err(Errno::INTR) => continue,
                Ok(None) => (),
                Err(e) => return Err(e.into()),
            }
            if !announced_hold {
                eprintln!("runner capacity held until local descendants stop");
                announced_hold = true;
            }
            // Reparenting can reveal more children as each parent exits. A
            // scan merely supplies candidates; only wait(ECHILD) proves stop.
            let parent = std::process::id().to_string();
            for entry in fs::read_dir("/proc")? {
                let entry = entry?;
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse().ok())
                    .and_then(Pid::from_raw)
                else {
                    continue;
                };
                let stat = match fs::read(entry.path().join("stat")) {
                    Ok(value) => value,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                // The command name in parentheses can itself contain spaces or ')'.
                let ppid = stat.rsplit(|b| *b == b')').next().and_then(|rest| {
                    rest.split(|b| b.is_ascii_whitespace())
                        .filter(|s| !s.is_empty())
                        .nth(1)
                });
                if ppid == Some(parent.as_bytes()) {
                    stop_child(pid)?;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop_child(pid: Pid) -> Result<()> {
        let handle = match process::pidfd_open(pid, PidfdFlags::empty()) {
            Err(Errno::SRCH) => return Ok(()),
            result => result?,
        };
        // The number may have been recycled since the scan. Verify our
        // parent/child relationship on the same handle used for signaling.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        match process::waitid(WaitId::PidFd(handle.as_fd()), options) {
            Err(Errno::CHILD | Errno::SRCH) | Ok(Some(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(None) => (),
        }
        match process::pidfd_send_signal(&handle, Signal::KILL) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{enable, stop_descendants};

#[cfg(not(target_os = "linux"))]
pub fn enable() -> anyhow::Result<()> {
    anyhow::bail!("local runner supervision requires Linux")
}
#[cfg(not(target_os = "linux"))]
pub fn stop_descendants() -> anyhow::Result<()> {
    anyhow::bail!("local runner supervision requires Linux")
}
