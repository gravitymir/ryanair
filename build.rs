//! Иконка exe (assets/icon.ico: синий квадрат, золотая арфа) - ресурсом Windows.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        if let Err(e) = res.compile() {
            // Нет rc.exe (Windows SDK) - собираемся без иконки, а не падаем.
            println!("cargo:warning=иконка не вшита: {e}");
        }
    }
}
