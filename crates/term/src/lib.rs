//! How `subimago` and `subimago-server` write to a terminal. Colours, symbols and progress are for a person who looks: where the output
//! goes to a pipe or a file, it is plain text, which scripts can count on.

pub mod format;
pub mod help;
pub mod progress;
pub mod report;
pub mod style;
