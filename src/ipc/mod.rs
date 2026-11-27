//! IPC：Unix socket + 行分隔 JSON（`docs/adr/0007`）。
//!
//! 三类消息：命令（走动作表）、查询（返回 JSON）、订阅（事件流）。
//! 事件格式从第一天带版本号，因为它是公开 API。

mod protocol;
pub mod server;

pub use protocol::{Event, PROTOCOL_VERSION, Query, Request, Topic, socket_path, socket_path_in};
pub use server::IpcServer;
