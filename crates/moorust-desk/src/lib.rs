//! What desktop applications are built from; also used by the browser, which is built apart.

pub mod app;
pub mod canvas;
pub mod clip;
pub mod dialog;
pub mod ipc;
pub mod keys;
pub mod print;
pub mod rfb;
pub mod ui;
pub mod uri;
// Shared with the shell so the terminal and the programs in it agree on how many
// columns each character takes.
#[path = "../../moorust-sh/src/unicode.rs"]
pub mod unicode;
