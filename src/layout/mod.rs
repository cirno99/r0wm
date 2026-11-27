//! 布局层：纯数据、纯函数。
//!
//! 铁律（`docs/adr/0002`、共识「单 crate + 依赖隔离」）：
//! **本模块及其子模块不 import Smithay**。输入是输出矩形、bar 占用与行状态，输出是
//! 目标矩形（`CONTEXT.md` 的「目标矩形」）。这样整层可以脱离合成器做单元测试。

pub mod bsp;
mod common;
pub mod scroll;
pub mod workspace;

pub use common::{
    BarSpace, Direction, Fraction, Rect, ResizeEdges, TiledLayout, TitleSlice, lowest_tag,
    row_areas, tags_in, work_area,
};
pub use workspace::{Workspace, WorkspaceSet};
