fn main() {
    // WinFsp's DLL lives in its install directory, not on the PATH. Delay
    // loading lets `winfsp_init` find and load it at run time, and lets the
    // commands that never mount run on machines without WinFsp.
    #[cfg(windows)]
    winfsp::build::winfsp_link_delayload();
}
