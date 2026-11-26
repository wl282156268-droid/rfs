fn main() {
    // WinFsp 的 DLL 延迟加载：没装 WinFsp 时程序能启动并给出明确提示，而不是系统弹窗报“缺少 DLL”。
    #[cfg(windows)]
    winfsp::build::winfsp_link_delayload();
}
