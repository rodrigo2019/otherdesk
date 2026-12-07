//! Puts the Otherdesk icon and version details into the Windows .exe, so
//! Explorer, the taskbar and Task Manager show them.

fn main() {
    const ICON: &str = "../../assets/brand/otherdesk.ico";
    println!("cargo:rerun-if-changed={ICON}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    // Id 1 is `APP_ICON_ID` in main.rs, which the app's windows load.
    res.set_icon_with_id(ICON, "1")
        .set("ProductName", "Otherdesk")
        // Task Manager lists the process under its file description.
        .set("FileDescription", "Otherdesk");
    if let Err(e) = res.compile() {
        panic!("couldn't embed the Windows icon: {e}");
    }
}
