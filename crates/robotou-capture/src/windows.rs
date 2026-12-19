use super::{Command, Error, Image, Selection, MAX_BYTES};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

pub(super) fn capture(selection: &Selection) -> Result<Image, Error> {
    run(selection, include_str!("region.ps1"))
}

fn run(selection: &Selection, script: &str) -> Result<Image, Error> {
    // Do not resolve executable names or scripts relative to the workspace.
    let mut path = [0u16; 512];
    // SAFETY: path has exactly the number of writable UTF-16 units passed.
    let n = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    if n == 0 || n >= path.len() {
        return Err(Error::Unavailable);
    }
    let system = PathBuf::from(String::from_utf16(&path[..n]).map_err(|_| Error::Unavailable)?);
    let mut cmd = Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"));
    cmd.current_dir(system)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            &format!("{}\n{script}", include_str!("png.ps1")),
        ]);
    Image::decode(&selection.run(&mut cmd, MAX_BYTES)?)
}

#[test]
fn synthetic_bitmap_round_trips_through_the_redirected_png_pipe() {
    let selection = Selection {
        cancel: Default::default(),
        deadline: std::time::Instant::now() + super::TIMEOUT,
    };
    let image = run(
        &selection,
        r#"
        $ErrorActionPreference = 'Stop'
        Add-Type -AssemblyName System.Drawing
        $bitmap = [Drawing.Bitmap]::new(1, 1)
        $bitmap.SetPixel(0, 0, [Drawing.Color]::Red)
        try { Write-RegionPng $bitmap } finally { $bitmap.Dispose() }
    "#,
    )
    .unwrap();
    assert_eq!((image.width, image.height), (1, 1));
    assert_eq!(&image.pixels()[..3], &[255, 0, 0]);
}
