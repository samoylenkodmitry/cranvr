//! cranvr: the window for cranvr-host. It starts and stops the host, pairs headsets, sets the
//! stream quality, shows the Mac desktop in VR, and starts Windows games under Wine.

mod appinfo;
mod backend;
mod black_eye;
mod game_run;
mod launch;
mod microphone;
mod openvr;
mod pages;
mod pending;
mod recommend;
mod recorder;
mod run;
mod setup;
mod steam;
mod steam_cloud;
mod system;
mod ui;
mod update;
mod usb;
mod vr_system;
mod vr_window;
mod wine_crash;

use cranpose::AppLauncher;

/// Stops any running recording and the host once: on window close, Cmd-Q, the Quit menu,
/// SIGTERM/SIGINT/SIGHUP, or a panic unwind. On a macOS logout or shutdown, AppKit calls `exit()`
/// after `NSTerminateNow` without returning from `try_run`. `winit-appkit` borrows `&mut app`
/// inside `run_app_on_demand`, so `applicationWillTerminate:` drops only that reference and runs
/// no destructor on the app closure. At a real logout, macOS ends every process. The host's
/// parent-watch thread (`host/src/status.rs`) also ends the host when its parent exits. The
/// recorder's journal (`recorder.rs`) keeps a running recording whole after a kill.
pub(crate) fn stop_at_exit() {
    static STOPPED: std::sync::Once = std::sync::Once::new();
    STOPPED.call_once(|| {
        recorder::stop_at_exit();
        backend::stop_host();
    });
}

/// Runs `stop_at_exit` when the app closure is dropped, such as on a panic unwind inside `try_run`.
struct ExitCleanup;

impl Drop for ExitCleanup {
    fn drop(&mut self) {
        stop_at_exit();
    }
}

/// SIGTERM, SIGINT and SIGHUP end the app as a close of its window does: a recording that runs stops
/// first (recorder.rs), then the host. An update of the app, `kill` and a logout send SIGTERM. Without
/// this the app died at once and left the headset's recorder running (2026-11-27).
fn end_on_signals() {
    use std::sync::atomic::{AtomicI32, Ordering};
    // The handler may only write to a pipe: a thread does the work
    static PIPE: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn on_signal(_: libc::c_int) {
        let fd = PIPE.load(Ordering::Relaxed);
        if fd >= 0 {
            // SAFETY: write is safe in a signal handler; one byte wakes the thread
            unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        }
    }
    let mut fds = [0; 2];
    // SAFETY: pipe fills `fds`; the ends close with the process and stay out of child processes
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    PIPE.store(fds[1], Ordering::Relaxed);
    let handler = on_signal as extern "C" fn(libc::c_int);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler is async-signal-safe
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
    std::thread::Builder::new()
        .name("cranvr-signals".into())
        .spawn(move || {
            let mut byte = 0u8;
            // SAFETY: read fills one byte; an interrupted read tries again
            while unsafe { libc::read(fds[0], (&mut byte as *mut u8).cast(), 1) } != 1 {}
            eprintln!("cranvr: a signal ends the app");
            stop_at_exit();
            // The window's loop still runs on the main thread: no exit handler of AppKit or Metal
            // may wait for it
            // SAFETY: _exit ends the process at once, which is the purpose here
            unsafe { libc::_exit(0) };
        })
        .ok();
}

fn main() {
    end_on_signals();
    // Wine's driver reads the microphone's source from a file: it holds the choice from the start
    let settings = backend::Settings::load();
    if let Err(e) = microphone::write_choice(&backend::config_dir(), &settings.microphone) {
        eprintln!("cranvr: the microphone's choice is not written: {e}");
    }
    // A test beside the user's app runs with no window (see run.rs)
    if std::env::args().any(|arg| arg == "--headless") {
        run::headless();
        stop_at_exit();
        return;
    }
    let cleanup = ExitCleanup;
    let result = AppLauncher::new().with_title("cranvr").with_size(820, 760).try_run(move || {
        let _keep = &cleanup;
        ui::CranvrApp();
    });
    stop_at_exit();
    if let Err(error) = result {
        eprintln!("cranvr: {error}");
        std::process::exit(1);
    }
}
