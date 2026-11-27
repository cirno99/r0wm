//! 通知：`org.freedesktop.Notifications` 的状态机（纯数据，无 D-Bus / Smithay 依赖）。
//!
//! 对标基线 `src/notify.c`：**屏幕上一次只显示一条**，其余排队，关掉的进一小段
//! 历史。这里只负责「哪条在显示、什么时候过期、该发什么信号」，D-Bus 与绘制
//! 分别在 `service` 和 `ui::bar` 里。时间由调用者以单调毫秒传入，单测因此
//! 可以精确控制过期与 hold。
//!
//! 基线的几条硬规则在这里原样保留：
//!
//! - `expire_timeout <= 0` 用服务端默认值，`> 60s` 截到 60s；critical 永不自动过期；
//! - 同 id、或同 app + stack tag 的通知原地更新，排队中的也一样；
//! - 取消（`CloseNotification`）的不进历史，其余关闭都进；
//! - transient 的通知既不进历史也不占位。

mod service;
mod store;

pub use service::{NotifyHandle, start as start_service};
#[cfg(test)]
pub(crate) use store::compose_text;
pub use store::{
    ACT_MAX, Action, CloseReason, Event, HIST_MAX, ICON_SIDE_MAX, ICON_SIZE, Icon, Incoming, Item,
    Notification, QUEUE_MAX, Snapshot, Store, TEXT_MAX, TIMEOUT_MAX_MS, Urgency, demarkup,
};
