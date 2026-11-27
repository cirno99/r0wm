use crate::cli::{Backend, Options};

/// 启动合成器。阻塞运行事件循环，直到退出。
pub fn run(options: Options) -> anyhow::Result<()> {
    match options.backend {
        Backend::Winit => run_nested(options),
        Backend::Udev => run_udev(options),
    }
}

#[cfg(feature = "winit")]
fn run_nested(options: Options) -> anyhow::Result<()> {
    crate::backend::winit::run(options)
}

#[cfg(not(feature = "winit"))]
fn run_nested(_options: Options) -> anyhow::Result<()> {
    anyhow::bail!("本二进制未编入 winit 嵌套后端（--features winit）")
}

#[cfg(feature = "udev")]
fn run_udev(options: Options) -> anyhow::Result<()> {
    crate::backend::udev::run(options)
}

#[cfg(not(feature = "udev"))]
fn run_udev(_options: Options) -> anyhow::Result<()> {
    anyhow::bail!("本二进制未编入 udev 后端（--features udev）")
}
