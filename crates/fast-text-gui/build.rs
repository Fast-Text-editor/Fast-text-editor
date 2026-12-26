//! Embeds Windows VERSIONINFO metadata (product name, description, company,
//! version) into the Windows binary so it doesn't look like an anonymous
//! payload to heuristic scanners. No-op on non-Windows targets.

fn main() {
    #[cfg(windows)]
    {
        let version = format!("{}.0", env!("CARGO_PKG_VERSION"));
        let mut res = winresource::WindowsResource::new();
        res.set("CompanyName", "Fast Text contributors");
        res.set("FileDescription", "Fast Text native desktop editor");
        res.set("ProductName", "Fast Text");
        res.set("FileVersion", &version);
        res.set("ProductVersion", &version);
        res.set(
            "LegalCopyright",
            "Copyright (c) 2026 Fast Text contributors",
        );
        res.set("OriginalFilename", "fast-text-gui.exe");
        res.compile()
            .expect("failed to embed Windows version resource");
    }
}
