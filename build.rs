// 把程式圖示嵌進 exe：檔案總管、捷徑、檔案關聯（DefaultIcon 指向 exe,0）都靠它
fn main() {
    println!("cargo:rerun-if-changed=assets/hosee.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/hosee.ico");
        res.set("ProductName", "hoSee");
        res.set("FileDescription", "hoSee 看圖軟體");
        if let Err(e) = res.compile() {
            panic!("嵌入程式圖示失敗（需要 Windows SDK 的 rc.exe）：{e}");
        }
    }
}
