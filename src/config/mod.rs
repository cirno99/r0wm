//! 配置：niri 风格的 KDL（`docs/adr/0006` 修订）。
//!
//! 约定：**解析失败绝不 panic**。`Config::load` 返回 `Result`，调用者（合成器）
//! 在热重载失败时保留上一份有效配置。
//!
//! 示例见仓库根目录的 `examples/config.kdl`；语法尽量贴近 niri：
//!
//! ```kdl
//! input {
//!     keyboard {
//!         xkb { layout "us,cn"; variant ",pinyin"; }
//!     }
//! }
//!
//! output "eDP-1" { scale 1.5; position x=0 y=0; }
//!
//! layout {
//!     default "bsp"
//!     default-column-width { proportion 0.5; }
//! }
//!
//! binds {
//!     Mod+Return { spawn "foot"; }
//!     Mod+Q { close-window; }
//! }
//! ```

mod kdl;
mod settings;

pub use settings::{
    BarPosition, Config, General, InputConfig, KeyBind, KeyboardConfig, LayoutConfig, LayoutName,
    OutputConfig, RunnerIcons,
};
