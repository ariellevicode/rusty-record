//! Run a helper program (yt-dlp) so that it *and everything it starts* can be
//! stopped together.
//!
//! Killing just the process we started isn't enough:
//! - On Windows, yt-dlp.exe is a small launcher that starts a second
//!   yt-dlp.exe (the real one), which in turn starts deno.exe to solve
//!   YouTube's challenges. `Child::kill` only ends the launcher, so the real
//!   yt-dlp and deno kept running, downloading and using CPU and RAM.
//! - Rust never kills a child on its own, so quitting the app mid-download
//!   left all of them running too.
//!
//! So on Windows the program runs inside a job object that ends every process
//! in it when it's killed or when its handle closes (also if the app quits or
//! crashes). On other systems it gets its own process group, which we kill.

use std::io;
use std::process::{Child, Command, ExitStatus};

pub struct ProcessTree {
    child: Child,
    #[cfg(windows)]
    job: Option<win::Job>,
}

impl ProcessTree {
    pub fn spawn(cmd: &mut Command) -> io::Result<ProcessTree> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group, so the whole tree can be killed at once.
            cmd.process_group(0);
        }
        // On Linux a program that was just written can't be started while
        // another thread's child still holds it open ("text file busy"), which
        // happens in the tests; a moment later it can.
        let mut tries = 0;
        let child = loop {
            match cmd.spawn() {
                Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                r => break r?,
            }
        };
        #[cfg(windows)]
        {
            // Children the program starts from now on land in the job too.
            // (The launcher needs far longer to start its child than this takes.)
            let job = win::Job::new().and_then(|j| j.assign(&child).map(|_| j));
            if let Err(e) = &job {
                eprintln!("couldn't put the downloader in a job object: {e}");
            }
            Ok(ProcessTree { child, job: job.ok() })
        }
        #[cfg(not(windows))]
        Ok(ProcessTree { child })
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// End the program and everything it started.
    pub fn kill(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(self.child.id()) {
            // Negative pid = the whole process group.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        // Nothing it started may outlive it.
        self.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct Job(HANDLE);

    // The handle is only a kernel object reference; using it from another
    // thread is fine.
    unsafe impl Send for Job {}

    impl Job {
        pub fn new() -> io::Result<Job> {
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let job = Job(h);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(job)
            }
        }

        pub fn assign(&self, child: &Child) -> io::Result<()> {
            let ok = unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // KILL_ON_JOB_CLOSE: closing the last handle ends what's left.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Running (a zombie waiting to be reaped counts as gone).
    fn alive(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat.rsplit(')').next().unwrap_or("").trim_start().starts_with('Z'),
            Err(_) => false,
        }
    }

    #[test]
    fn kill_ends_grandchildren() {
        // A shell that starts a long sleep in the background, like yt-dlp
        // starting deno, and prints its pid.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 60 & echo $!; wait"]).stdout(std::process::Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut cmd).unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(tree.child_mut().stdout.take().unwrap()), &mut line)
            .unwrap();
        let grandchild: i32 = line.trim().parse().unwrap();
        assert!(alive(grandchild));
        tree.kill();
        tree.wait().unwrap();
        let t = Instant::now();
        while alive(grandchild) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(grandchild), "grandchild still running");
    }
}
