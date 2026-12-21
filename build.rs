fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/eithne.ico");
        res.set("ProductName", "Eithne");
        res.set("FileDescription", "Eithne terminal");
        res.compile()
            .expect("failed to compile Windows resources (rc.exe)");
    }
    println!("cargo:rerun-if-changed=assets/eithne.ico");
}
