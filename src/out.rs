//! Printing a command's output. First in each binary, for its macros.

/// `print!`/`println!` for command output that may go into a pipe. A reader
/// that stops early (`| head`) ends the process quietly instead of making
/// it panic.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = write!(std::io::stdout(), $($arg)*) {
            $crate::out::stdout_failed(e)
        }
    }};
}
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout(), $($arg)*) {
            $crate::out::stdout_failed(e)
        }
    }};
}

pub fn stdout_failed(e: std::io::Error) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    eprintln!("owlterm: writing to stdout: {e}");
    std::process::exit(1);
}
