fn main() {
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=assets/AppIcon.ico");
        println!("cargo:rerun-if-changed=app.rc");
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/AppIcon.ico");
        resource
            .compile()
            .expect("failed to embed Windows icon resource");
    }
}
