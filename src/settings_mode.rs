//! Iced-free theme mode mirror for the synced `settings.rs` and `mcp.rs` modules.

#[allow(dead_code)] // mirrors iced::theme::Mode, where Mode::None is constructed by iced
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Light,
    Dark,
    None,
}
