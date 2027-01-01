//! A terminal on this machine for a shell in the folder of an app that runs as
//! a plain process: a pseudoterminal on Unix, a pseudoconsole on Windows.

use super::engine::Size;
use std::{fs::File, io, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::oneshot,
};

/// How long what a shell left running may still print once it has ended.
const LAST_WORDS: Duration = Duration::from_millis(300);

/// A shell in `folder` with these variables besides the server's own, in a
/// terminal of this size. What is written to the stream is typed there, and
/// dropping the stream ends the shell. Must be called on the async runtime.
pub fn open(
    folder: &Path,
    env: &[(String, String)],
    size: Size,
) -> io::Result<(DuplexStream, Arc<imp::Screen>)> {
    let shell = imp::start(folder, env, size)?;
    let screen = shell.screen.clone();
    let (near, far) = tokio::io::duplex(16 * 1024);
    tokio::spawn(carry(shell, far));
    Ok((near, screen))
}

#[cfg(windows)]
pub use imp::console_shell;
pub use imp::Screen;

/// A shell that was started, and both ends of its terminal.
pub struct Started {
    output: File,
    typed: File,
    screen: Arc<imp::Screen>,
    stop: imp::Stop,
    /// Told once the shell itself has ended.
    ended: oneshot::Receiver<()>,
}

/// Carry bytes both ways until the shell ends or nobody is there any more.
async fn carry(shell: Started, far: DuplexStream) {
    let Started {
        output,
        typed,
        stop,
        mut ended,
        ..
    } = shell;
    let (mut output, mut typed) = (
        tokio::fs::File::from_std(output),
        tokio::fs::File::from_std(typed),
    );
    let (mut keys, mut shown) = tokio::io::split(far);
    let typing = tokio::io::copy(&mut keys, &mut typed);
    let showing = async {
        let mut buf = vec![0u8; 16 * 1024];
        // Something it started may hold the terminal open for ever, so the
        // end of the output is not waited for once the shell is gone.
        let mut over = false;
        loop {
            tokio::select! {
                read = output.read(&mut buf) => {
                    let Ok(n @ 1..) = read else { break };
                    if shown.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                _ = &mut ended, if !over => over = true,
                _ = tokio::time::sleep(LAST_WORDS), if over => break,
            }
        }
    };
    tokio::select! {
        _ = typing => {}
        () = showing => {}
    }
    stop.now();
}

#[cfg(unix)]
mod imp {
    use super::{oneshot, Arc, File, Path, Size, Started};
    use std::{
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::process::CommandExt,
        },
        process::{Command, Stdio},
        sync::Mutex,
    };

    /// Sets the terminal's size.
    pub struct Screen(OwnedFd);

    fn window((rows, cols): Size) -> libc::winsize {
        libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }

    impl Screen {
        pub fn set(&self, size: Size) {
            let size = window(size);
            // SAFETY: a live descriptor and a winsize, which the call reads.
            unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
        }
    }

    /// Ends the shell: its process, until it has been waited for.
    pub struct Stop(Arc<Mutex<Option<i32>>>);

    impl Stop {
        pub fn now(self) {
            // Held while signalling: the number is not another process's as
            // long as the shell has not been waited for.
            let running = self.0.lock().unwrap();
            if let Some(pid) = *running {
                // The shell passes a hang-up on to what it runs.
                // SAFETY: plain calls with a process (group) number.
                unsafe { libc::kill(-pid, libc::SIGHUP) };
            }
            drop(running);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(2));
                if let Some(pid) = *self.0.lock().unwrap() {
                    // SAFETY: as above.
                    unsafe { libc::kill(-pid, libc::SIGKILL) };
                }
            });
        }
    }

    pub fn start(folder: &Path, env: &[(String, String)], size: Size) -> io::Result<Started> {
        let (mut ours, mut theirs) = (-1, -1);
        let mut size = window(size);
        // SAFETY: two integers to fill and a winsize to read; no name and no
        // settings are asked for.
        let made = unsafe {
            libc::openpty(
                &mut ours,
                &mut theirs,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                // Asked for as changeable on macOS only.
                std::ptr::from_mut(&mut size),
            )
        };
        if made != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both were just opened and belong to nobody else.
        let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
        for fd in [&ours, &theirs] {
            // Other programs the server starts must not hold this terminal open.
            // SAFETY: a live descriptor.
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let mut shell = Command::new("sh");
        shell
            .args([
                "-c",
                "command -v bash >/dev/null 2>&1 && exec bash; exec sh",
            ])
            .current_dir(folder)
            .env("TERM", "xterm-256color")
            .envs(env.iter().cloned())
            .stdin(Stdio::from(theirs.try_clone()?))
            .stdout(Stdio::from(theirs.try_clone()?))
            .stderr(Stdio::from(theirs));
        // SAFETY: between fork and exec only these two calls are made, both
        // allowed there; input is the terminal by then.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let (output, typed) = (File::from(ours.try_clone()?), File::from(ours.try_clone()?));
        let mut child = shell.spawn()?;
        // The command holds our copies of its side of the terminal.
        drop(shell);
        let pid = child.id() as i32;
        let running = Arc::new(Mutex::new(Some(pid)));
        let (over, ended) = oneshot::channel();
        let stop = Stop(running.clone());
        std::thread::spawn(move || {
            // Seen to have ended, and only then waited for, so that its number
            // is given up under the lock.
            // SAFETY: a siginfo to fill, for a child of this process.
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                while libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                ) != 0
                    && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                {
                }
            }
            let mut running = running.lock().unwrap();
            let _ = child.wait();
            *running = None;
            let _ = over.send(());
        });
        Ok(Started {
            output,
            typed,
            screen: Arc::new(Screen(ours)),
            stop,
            ended,
        })
    }
}

#[cfg(windows)]
mod imp {
    use super::{super::job::Job, oneshot, Arc, File, Path, Size, Started};
    use std::{
        collections::BTreeMap,
        ffi::{OsStr, OsString},
        io,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr::{null, null_mut},
        sync::Mutex,
    };
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Console::{
                ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole,
                SetConsoleCtrlHandler, COORD, HPCON,
            },
            Threading::{
                CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
                ResumeThread, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
                CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
                INFINITE, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                STARTF_USESTDHANDLES, STARTUPINFOEXW,
            },
        },
    };

    /// The pseudoconsole, until it is closed.
    pub struct Screen(Mutex<Option<HPCON>>);

    fn coord((rows, cols): Size) -> COORD {
        let side = |n: u16| n.clamp(1, i16::MAX as u16) as i16;
        COORD {
            X: side(cols),
            Y: side(rows),
        }
    }

    impl Screen {
        pub fn set(&self, size: Size) {
            if let Some(console) = *self.0.lock().unwrap() {
                // SAFETY: open for as long as the lock is held.
                unsafe { ResizePseudoConsole(console, coord(size)) };
            }
        }

        /// Ends the output, after what is still to come of it.
        fn close(&self) {
            let console = self.0.lock().unwrap().take();
            if let Some(console) = console {
                // SAFETY: taken out, so nobody else uses or closes it.
                unsafe { ClosePseudoConsole(console) };
            }
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            self.close();
        }
    }

    /// Ends the shell and everything it started.
    pub struct Stop(Job);

    impl Stop {
        pub fn now(self) {
            self.0.stop();
        }
    }

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    /// `NAME=value` for each variable, in order, as a new process takes them.
    /// Names that differ in case only are one variable.
    fn block(
        ours: impl Iterator<Item = (OsString, OsString)>,
        more: &[(String, String)],
    ) -> Vec<u16> {
        let more = more.iter().map(|(k, v)| (k.into(), v.into()));
        let mut all: BTreeMap<OsString, (OsString, OsString)> = BTreeMap::new();
        for (name, value) in ours.chain(more) {
            all.insert(name.to_ascii_uppercase(), (name, value));
        }
        let mut block = Vec::new();
        for (name, value) in all.into_values() {
            let line = name
                .encode_wide()
                .chain([u16::from(b'=')])
                .chain(value.encode_wide());
            // A zero would end the variable, and begin one nobody set.
            block.extend(line.filter(|c| *c != 0));
            block.push(0);
        }
        block.push(0);
        block
    }

    pub fn start(folder: &Path, env: &[(String, String)], size: Size) -> io::Result<Started> {
        let (its_input, typed) = io::pipe()?;
        let (output, its_output) = io::pipe()?;
        let (its_input, its_output) = (OwnedHandle::from(its_input), OwnedHandle::from(its_output));
        let mut console: HPCON = 0;
        // SAFETY: two live pipe ends, which the call copies, and a place for
        // the result.
        let made = unsafe {
            CreatePseudoConsole(
                coord(size),
                its_input.as_raw_handle(),
                its_output.as_raw_handle(),
                0,
                &mut console,
            )
        };
        if made != 0 {
            return Err(io::Error::from_raw_os_error(made));
        }
        // Owned from here: closed on every way out.
        let screen = Arc::new(Screen(Mutex::new(Some(console))));
        // Only the console holds these now, so its end is the output's end.
        drop((its_input, its_output));

        // By way of this program, see `console_shell`.
        let program = wide(std::env::current_exe()?.as_os_str());
        let mut line = wide(OsStr::new("freeway console-shell"));
        let folder = wide(folder.as_os_str());
        let env = block(std::env::vars_os(), env);
        let process = spawn_in(console, &program, &mut line, &folder, &env)?;

        let (over, ended) = oneshot::channel();
        let (waited, job) = process;
        let its_screen = screen.clone();
        std::thread::spawn(move || {
            // SAFETY: a live process handle, owned by this thread.
            unsafe { WaitForSingleObject(waited.as_raw_handle(), INFINITE) };
            its_screen.close();
            let _ = over.send(());
        });
        Ok(Started {
            output: File::from(OwnedHandle::from(output)),
            typed: File::from(OwnedHandle::from(typed)),
            screen,
            stop: Stop(job),
            ended,
        })
    }

    /// Run the command prompt in the console this program was started in, and
    /// return the code it ends with. Whether Ctrl+C is ignored is inherited
    /// on Windows, and a server started in the background may ignore it: set
    /// right here, where it changes nothing for the server.
    pub fn console_shell() -> io::Result<i32> {
        /// Ctrl+C is for what runs in the console and not for this program.
        unsafe extern "system" fn not_for_us(_: u32) -> i32 {
            1
        }
        // SAFETY: the first call takes no handler, and the second one that
        // does nothing and lives as long as the program.
        unsafe {
            SetConsoleCtrlHandler(None, 0);
            SetConsoleCtrlHandler(Some(not_for_us), 1);
        }
        let program = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let ended = std::process::Command::new(program).arg("/D").status()?;
        Ok(ended.code().unwrap_or(1))
    }

    /// Start a program attached to a pseudoconsole, in a job of its own. Every
    /// text ends with a zero.
    fn spawn_in(
        console: HPCON,
        program: &[u16],
        line: &mut [u16],
        folder: &[u16],
        env: &[u16],
    ) -> io::Result<(OwnedHandle, Job)> {
        let mut bytes = 0;
        // SAFETY: asks only how large the list must be.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        // Of a type that is aligned as the list needs to be.
        let mut list = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
        let list = list.as_mut_ptr().cast();
        // SAFETY: the buffer has the size asked for, and outlives every use.
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: plain data for which all-zero is a valid value.
        let mut how: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        how.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        // No handles, said outright: otherwise it would write to the
        // server's own output where that is not a console.
        how.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        how.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        how.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        how.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        how.lpAttributeList = list;
        // SAFETY: as above.
        let mut made: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the list was set up above. This attribute's value is the
        // console's handle itself, not a pointer to it. All texts end with a
        // zero, the command line may be written to, and nothing is inherited.
        let started = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as *const _,
                std::mem::size_of::<HPCON>(),
                null_mut(),
                null(),
            ) != 0
                && CreateProcessW(
                    program.as_ptr(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                    env.as_ptr().cast(),
                    folder.as_ptr(),
                    (&raw const how).cast(),
                    &mut made,
                ) != 0
        };
        // Read before the next call, which could replace it.
        let failed = io::Error::last_os_error();
        // SAFETY: set up above, and not used after this.
        unsafe { DeleteProcThreadAttributeList(list) };
        if !started {
            return Err(failed);
        }
        let own = |handle: HANDLE| {
            // SAFETY: both handles are new and this function's to close.
            unsafe { OwnedHandle::from_raw_handle(handle) }
        };
        let (process, thread) = (own(made.hProcess), own(made.hThread));
        // In the job before its first step, so nothing it starts is missed.
        let job = Job::owning(process.as_raw_handle()).inspect_err(|_| {
            // SAFETY: a live process handle.
            unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        })?;
        // SAFETY: a live thread handle.
        unsafe { ResumeThread(thread.as_raw_handle()) };
        Ok((process, job))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn variables_are_handed_over_once_each_in_order() {
            let ours = [("Path", "one"), ("b", "2")].map(|(k, v)| (k.into(), v.into()));
            let more = [("PATH", "two"), ("A", "x\0EVIL=1")];
            let more = more.map(|(k, v)| (k.to_string(), v.to_string()));
            let made = String::from_utf16(&block(ours.into_iter(), &more)).unwrap();
            assert_eq!(made, "A=xEVIL=1\0b=2\0PATH=two\0\0");
        }

        #[test]
        fn a_screen_has_a_size_windows_can_take() {
            let c = coord((0, u16::MAX));
            assert_eq!((c.X, c.Y), (i16::MAX, 1));
        }
    }
}
