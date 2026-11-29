use std::fmt::Arguments;

pub fn stamp() -> humantime::Rfc3339Timestamp {
    humantime::format_rfc3339_seconds(std::time::SystemTime::now())
}

pub fn write_line(message: Arguments) {
    vm_log::write_line(format_args!("{} {message}", stamp()));
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write_line(format_args!($($arg)*))
    };
}
