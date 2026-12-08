//! Puts the Otherdesk icon and version details into the Windows .exe, so
//! Explorer's Properties and the setup's updates see which version it is.

fn main() {
    const ICON: &str = "../../assets/brand/otherdesk.ico";
    println!("cargo:rerun-if-changed={ICON}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // FileVersion and ProductVersion come from the package's version.
    let mut res = winresource::WindowsResource::new();
    res.set_icon(ICON)
        .set("ProductName", "Otherdesk")
        // Task Manager lists the service and the command line under it.
        .set("FileDescription", "Otherdesk service and command line");
    if let Err(e) = res.compile() {
        panic!("couldn't embed the Windows icon: {e}");
    }
}
