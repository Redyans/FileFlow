use std::{env, fs, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=assets/FileFlow.ico");
    println!("cargo:rerun-if-env-changed=RC");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let ico = include_bytes!("assets/FileFlow.ico");
    fs::write(out.join("flow.ico"), ico).unwrap();
    // The source ICO contains uncompressed bottom-up BGRA bitmaps. Embed the
    // same 64px image for winit, without a PNG decoder or resampling on launch.
    let entry = ico[6..]
        .chunks_exact(16)
        .take(ico[4] as usize)
        .find(|e| e[..2] == [64, 64] && e[6..8] == [32, 0])
        .expect("缺少 64px 图标");
    let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
    let bitmap = &ico[offset..];
    assert_eq!(bitmap[..4], [40, 0, 0, 0], "需要 32 位 DIB 图标");
    let rgba: Vec<u8> = bitmap[40..40 + 64 * 64 * 4]
        .chunks_exact(64 * 4)
        .rev()
        .flat_map(|row| row.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]))
        .collect();
    fs::write(out.join("window.rgba"), rgba).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let tuple = version.replace('.', ",");
    fs::write(
        out.join("flow.rc"),
        format!(
            r#"#pragma code_page(65001)
1 ICON "flow.ico"
1 VERSIONINFO
FILEVERSION {tuple},0
PRODUCTVERSION {tuple},0
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
  BLOCK "080404b0"
  BEGIN
    VALUE "FileDescription", "FileFlow 文件同步与备份\0"
    VALUE "CompanyName", "WinTool\0"
    VALUE "FileVersion", "{version}\0"
    VALUE "InternalName", "FileFlow\0"
    VALUE "OriginalFilename", "FileFlow.exe\0"
    VALUE "ProductName", "FileFlow\0"
    VALUE "ProductVersion", "{version}\0"
  END
 END
 BLOCK "VarFileInfo"
 BEGIN
    VALUE "Translation", 0x0804, 1200
 END
END"#
        ),
    )
    .unwrap();
    let rc = env::var_os("RC").map(PathBuf::from).unwrap_or_else(|| {
        let base =
            PathBuf::from(env::var_os("ProgramFiles(x86)").unwrap()).join("Windows Kits/10/bin");
        fs::read_dir(base)
            .unwrap()
            .flatten()
            .map(|entry| entry.path().join("x64/rc.exe"))
            .filter(|p| p.is_file())
            .max()
            .expect("需要 Windows SDK 或设置 RC")
    });
    assert!(Command::new(rc)
        .current_dir(&out)
        .args(["/nologo", "/foflow.res", "flow.rc"])
        .status()
        .unwrap()
        .success());
    println!(
        "cargo:rustc-link-arg-bin=FileFlow={}",
        out.join("flow.res").display()
    );
}
