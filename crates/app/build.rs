//! Windows resources: the application icon and version info in maxly-gpui.exe.
//! `embed-resource` is a no-op on other targets, so Linux builds skip it.

fn main() {
    println!("cargo:rerun-if-changed=../../packaging/windows/maxly-gpui.rc");
    println!("cargo:rerun-if-changed=../../packaging/windows/maxly-gpui.ico");
    if let Err(err) = embed_resource::compile(
        "../../packaging/windows/maxly-gpui.rc",
        embed_resource::NONE,
    )
    .manifest_optional()
    {
        // The icon and version block are cosmetic; a toolchain without rc.exe
        // should still produce a working binary.
        println!("cargo:warning=cannot embed Windows resources: {err:?}");
    }
}
