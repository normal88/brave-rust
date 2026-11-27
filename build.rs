// Embeds the app icon (Brave's lion in black) into the .exe as icon resource #1,
// so Explorer, Task Manager and the taskbar show it.
fn main() {
    println!("cargo:rerun-if-changed=assets/brave-black.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("assets/brave-black.ico", "1");
        res.set("ProductName", "BraveRust");
        res.set("FileDescription", "BraveRust");
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed icon: {e}");
        }
    }
}
