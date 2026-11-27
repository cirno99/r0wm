//! 命令提示（runner）：输入行、候选、计算器与各个模式的派发。
//!
//! 对标基线 `src/runner.c`。这一层只做状态与过滤，不碰 Wayland/窗口：
//! 应用与命令由 [`apps`] 扫描，窗口列表与 tag 名由合成器通过
//! [`Runner::set_windows`] / [`Runner::set_tags`] 注入，执行结果用 [`Outcome`]
//! 交回合成器（它才知道怎么 spawn、怎么切 tag）。
//!
//! 键盘处理顺序也照抄基线：Ctrl 组合 → 功能键 → 可打印字节；缓冲区变更后
//! 重新过滤，Tab 补全时列表保持不动。

pub mod apps;
pub mod calc;

mod core;

pub use core::{BUF_MAX, Config, Key, Mode, Outcome, Prefixes, Runner, search_url};
