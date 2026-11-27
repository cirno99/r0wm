//! 合成器主体：把各子系统拼起来。
//!
//! M1 目标（见共识里的切片）：winit 嵌套启动、单输出、GL 渲染、xdg-shell、
//! 键鼠输入、浮动窗口能开能关能拖。平铺与 IPC 从 M2 起叠上来。

pub mod state;

mod actions;
mod focus;
mod focus_state;
mod geometry;
mod grabs;
mod handlers;
mod input;
mod keymap;
mod outputs;
mod overlay_ui;
mod run;
pub mod screencopy;
mod status;
mod windows;

#[cfg(feature = "xwayland")]
mod xwayland;

pub use actions::run_autostart;
pub use focus::KeyboardFocusTarget;
pub use run::run;
pub use state::State;
pub use status::{init_status_command, init_status_reader};
