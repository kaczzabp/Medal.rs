fn main() {
    slint_build::compile("ui/app.slint").expect("Failed to compile Slint UI");
    // The icon shown on the program file and its shortcuts.
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .compile()
        .expect("Failed to embed the icon");
}
