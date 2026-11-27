//! 叠在窗口之上的合成器自绘元素（bar 与光标）。

use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::{ImportAll, ImportMem};
use smithay::render_elements;

use super::cursor;

render_elements! {
    /// 叠在窗口之上的合成器自绘元素（bar 与光标）。
    pub OverlayElement<R> where R: ImportAll + ImportMem;
    Cursor=cursor::CursorRenderElement<R>,
    /// bar 是内存位图元素。
    Bar=MemoryRenderBufferRenderElement<R>,
}
