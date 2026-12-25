use std::path::PathBuf;

pub const PATH_ENV: &str = "EZPM_STUDIO_PATH";

pub fn find() -> Option<PathBuf> {
    match std::env::var_os(PATH_ENV) {
        Some(path) => Some(PathBuf::from(path)).filter(|path| path.is_file()),
        None => installed(),
    }
}

#[cfg(target_os = "macos")]
fn installed() -> Option<PathBuf> {
    let binary = "Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio";
    [Some(PathBuf::from("/")), std::env::home_dir()]
        .into_iter()
        .flatten()
        .map(|root| root.join(binary))
        .find(|path| path.is_file())
}

#[cfg(windows)]
fn installed() -> Option<PathBuf> {
    let versions = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Roblox\\Versions");
    std::fs::read_dir(versions)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join("RobloxStudioBeta.exe"))
        .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
        .max()
        .map(|(_, path)| path)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn installed() -> Option<PathBuf> {
    None
}
