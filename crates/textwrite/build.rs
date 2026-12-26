//! Embeds Windows VERSIONINFO metadata (product name, description, company,
//! version) into the Windows binaries so they don't look like anonymous
//! payloads to heuristic scanners. No-op on non-Windows targets.

fn main() {
    #[cfg(windows)]
    {
        let bin = std::env::var("CARGO_BIN_NAME").unwrap_or_else(|_| "textwrite".into());
        let (description, original_filename) = match bin.as_str() {
            "tw" => ("TextWrite scripting language (tw)", "tw.exe"),
            _ => ("TextWrite scripting language", "textwrite.exe"),
        };
        let version = format!("{}.0", env!("CARGO_PKG_VERSION"));
        let mut res = winresource::WindowsResource::new();
        res.set("CompanyName", "Fast Text contributors");
        res.set("FileDescription", description);
        res.set("ProductName", "Fast Text");
        res.set("FileVersion", &version);
        res.set("ProductVersion", &version);
        res.set(
            "LegalCopyright",
            "Copyright (c) 2026 Fast Text contributors",
        );
        res.set("OriginalFilename", original_filename);
        res.compile()
            .expect("failed to embed Windows version resource");
    }
}
