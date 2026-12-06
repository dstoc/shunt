//! Local Linux supervision. Each reaper owns a single execution tree.
//! A stop is verified only after the kernel reports no remaining children.

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::os::fd::AsFd;
    use std::time::Duration;

    use anyhow::{Context, Result, ensure};
    use rustix::io::Errno;
    use rustix::process::{self, Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, WaitOptions};

    pub fn has_parent(expected: u32) -> bool {
        process::getppid().is_some_and(|pid| pid.as_raw_nonzero().get() as u32 == expected)
    }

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
            for pid in direct_children()? {
                stop_child(pid)?;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A lost supervisor's descendants reparent here. Leave the healthy
    /// direct supervisor children alone; their PIDs are pinned by the caller.
    /// This cleanup never serves as proof for an individual reservation.
    pub fn stop_adopted(protected: &[u32]) -> Result<()> {
        loop {
            let mut found = false;
            for pid in direct_children()? {
                if !protected.contains(&(pid.as_raw_nonzero().get() as u32)) {
                    found = true;
                    stop_child(pid)?;
                }
            }
            if !found {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn direct_children() -> Result<Vec<Pid>> {
        let parent = std::process::id().to_string();
        let mut children = Vec::new();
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
                children.push(pid);
            }
        }
        Ok(children)
    }

    fn stop_child(pid: Pid) -> Result<()> {
        let handle = match process::pidfd_open(pid, PidfdFlags::empty()) {
            Err(Errno::SRCH) => return Ok(()),
            result => result?,
        };
        // The number may have been recycled since the scan. Verify our
        // parent/child relationship on the same handle used for signaling.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG;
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
pub use linux::{enable, has_parent, stop_adopted, stop_descendants};

#[cfg(not(target_os = "linux"))]
pub fn enable() -> anyhow::Result<()> {
    anyhow::bail!("local runner supervision requires Linux")
}
#[cfg(not(target_os = "linux"))]
pub fn stop_descendants() -> anyhow::Result<()> {
    anyhow::bail!("local runner supervision requires Linux")
}

#[cfg(not(target_os = "linux"))]
pub fn stop_adopted(_: &[u32]) -> anyhow::Result<()> {
    anyhow::bail!("local runner supervision requires Linux")
}

#[cfg(not(target_os = "linux"))]
pub fn has_parent(_: u32) -> bool {
    false
}
