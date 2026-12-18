//! Model-requested screenshot saving, gated to one user-selected directory.

use std::{
    borrow::Cow,
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use image::{ExtendedColorType, ImageEncoder, RgbaImage, codecs::png::PngEncoder};
use tokio_util::sync::CancellationToken;

use super::{ControlError, DesktopError};
use crate::desktop::NormRect;
use crate::models::ModelError;

/// Resolve the default screenshot directory from XDG_DOWNLOAD_DIR or the
/// freedesktop user-dirs.dirs configuration, falling back to ~/Downloads.
pub fn default_screenshot_dir() -> PathBuf {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(value) = env::var_os("XDG_DOWNLOAD_DIR").filter(|value| !value.is_empty()) {
        let value = value.to_string_lossy();
        let expanded = expand_home(&value, home.as_deref());
        if expanded.is_absolute() {
            return expanded;
        }
    }
    if let Some(home) = &home {
        let config_home = env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        if let Ok(source) = fs::read_to_string(config_home.join("user-dirs.dirs"))
            && let Some(download) = parse_download_dir(&source, home)
        {
            return download;
        }
        return home.join("Downloads");
    }
    PathBuf::from("Downloads")
}

fn parse_download_dir(source: &str, home: &Path) -> Option<PathBuf> {
    let mut found = None;
    for line in source.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some(value) = line.strip_prefix("XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let value = value.trim();
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => match value[1..].strip_suffix(quote) {
                Some(value) => value,
                None => continue,
            },
            Some(_) => value,
            None => continue,
        };
        let expanded = expand_home(value, Some(home));
        if expanded.is_absolute() {
            found = Some(expanded);
        }
    }
    found
}

fn expand_home(value: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(value);
    };
    if value == "$HOME" || value == "${HOME}" {
        return home.to_path_buf();
    }
    if let Some(rest) = value
        .strip_prefix("$HOME/")
        .or_else(|| value.strip_prefix("${HOME}/"))
    {
        return home.join(rest);
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(value)
}

/// A model-supplied filename must be a single simple component, never a path.
pub(crate) fn validate_filename(filename: &str) -> Result<(), String> {
    if filename.is_empty() || filename.chars().count() > 200 {
        return Err("filename must be between 1 and 200 characters".into());
    }
    if filename.trim() != filename {
        return Err("filename must not have leading or trailing whitespace".into());
    }
    if filename == "." || filename == ".." {
        return Err("filename must be a simple file name".into());
    }
    if filename.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | '\0' | ':' | '<' | '>' | '"' | '|' | '?' | '*'
            )
    }) {
        return Err("filename must not contain path separators or reserved characters".into());
    }
    let mut components = Path::new(filename).components();
    let occupies_entire_name = matches!(
        components.next(),
        Some(Component::Normal(part)) if part == std::ffi::OsStr::new(filename)
    );
    if !occupies_entire_name || components.next().is_some() {
        return Err("filename must be a single path component".into());
    }
    Ok(())
}

pub(crate) fn validate_region(region: NormRect) -> Result<(), String> {
    let values = [region.x, region.y, region.width, region.height];
    if values.iter().any(|value| !value.is_finite()) {
        return Err("region coordinates must be finite numbers in [0,1]".into());
    }
    if region.x < 0.0
        || region.y < 0.0
        || region.width <= 0.0
        || region.height <= 0.0
        || region.x + region.width > 1.0 + 1e-9
        || region.y + region.height > 1.0 + 1e-9
    {
        return Err("region must have positive width/height inside [0,1] screen fractions".into());
    }
    Ok(())
}

fn filename_for(raw: Option<&str>) -> Result<String, String> {
    if let Some(raw) = raw {
        validate_filename(raw)?;
        let lower = raw.to_ascii_lowercase();
        if lower.ends_with(".png") {
            Ok(raw.to_owned())
        } else {
            Ok(format!("{raw}.png"))
        }
    } else {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        Ok(format!("deskdive-screenshot-{millis}-{}.png", &suffix[..8]))
    }
}

fn crop<'a>(
    frame: &'a RgbaImage,
    region: Option<NormRect>,
) -> Result<Cow<'a, RgbaImage>, ControlError> {
    let (width, height) = frame.dimensions();
    if width == 0 || height == 0 {
        return Err(ControlError::InvalidRequest("empty screenshot".into()));
    }
    let Some(region) = region else {
        return Ok(Cow::Borrowed(frame));
    };
    validate_region(region).map_err(ControlError::InvalidRequest)?;
    let left = ((region.x * f64::from(width)).floor() as u32).min(width - 1);
    let top = ((region.y * f64::from(height)).floor() as u32).min(height - 1);
    let right = (((region.x + region.width) * f64::from(width)).ceil() as u32).min(width);
    let bottom = (((region.y + region.height) * f64::from(height)).ceil() as u32).min(height);
    let crop_width = right.saturating_sub(left).max(1).min(width - left);
    let crop_height = bottom.saturating_sub(top).max(1).min(height - top);
    Ok(Cow::Owned(
        image::imageops::crop_imm(frame, left, top, crop_width, crop_height).to_image(),
    ))
}

/// Encode and save frame (optionally cropped) inside directory.
pub(super) fn save(
    frame: &RgbaImage,
    directory: &Path,
    filename: Option<&str>,
    region: Option<NormRect>,
    cancel: Option<&CancellationToken>,
) -> Result<PathBuf, ControlError> {
    let cancelled = || cancel.is_some_and(CancellationToken::is_cancelled);
    if cancelled() {
        return Err(ControlError::Model(ModelError::Cancelled));
    }
    let name = filename_for(filename).map_err(ControlError::InvalidRequest)?;
    if let Some(region) = region {
        validate_region(region).map_err(ControlError::InvalidRequest)?;
    }
    if !directory.exists() {
        fs::create_dir_all(directory).map_err(|error| {
            DesktopError::Backend(format!("cannot create screenshot directory: {error}"))
        })?;
    }
    let directory = fs::canonicalize(directory).map_err(|error| {
        DesktopError::Backend(format!("cannot resolve screenshot directory: {error}"))
    })?;
    if !directory.is_dir() {
        return Err(ControlError::InvalidRequest(
            "screenshot directory is not a directory".into(),
        ));
    }
    let image = crop(frame, region)?;
    if cancelled() {
        return Err(ControlError::Model(ModelError::Cancelled));
    }
    let (width, height) = image.dimensions();
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)
        .map_err(|error| ControlError::Desktop(DesktopError::Backend(error.to_string())))?;
    if cancelled() {
        return Err(ControlError::Model(ModelError::Cancelled));
    }
    let target = directory.join(&name);
    if target.parent() != Some(directory.as_path()) {
        return Err(ControlError::InvalidRequest(
            "screenshot path escapes the configured directory".into(),
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                ControlError::InvalidRequest(format!("screenshot file already exists: {name}"))
            } else {
                ControlError::Desktop(DesktopError::Backend(format!(
                    "cannot create screenshot file: {error}"
                )))
            }
        })?;
    if let Err(error) = file.write_all(&png) {
        let _ = fs::remove_file(&target);
        return Err(ControlError::Desktop(DesktopError::Backend(format!(
            "cannot write screenshot file: {error}"
        ))));
    }
    if cancelled() {
        let _ = fs::remove_file(&target);
        return Err(ControlError::Model(ModelError::Cancelled));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xdg_user_dirs_download() {
        let home = Path::new("/home/alice");
        assert_eq!(
            parse_download_dir(r#"XDG_DOWNLOAD_DIR="$HOME/Downloads""#, home),
            Some(PathBuf::from("/home/alice/Downloads"))
        );
        assert_eq!(
            parse_download_dir(r#"XDG_DOWNLOAD_DIR="/srv/pictures""#, home),
            Some(PathBuf::from("/srv/pictures"))
        );
        assert_eq!(parse_download_dir("XDG_DOWNLOAD_DIR=relative", home), None);
        let source = "XDG_DOWNLOAD_DIR=\"unterminated\nXDG_DOWNLOAD_DIR=\"$HOME/first\"\nXDG_DOWNLOAD_DIR=\"/last\"\n";
        assert_eq!(
            parse_download_dir(source, home),
            Some(PathBuf::from("/last"))
        );
    }

    #[test]
    fn filename_gate_rejects_paths_traversal_and_windows_prefixes() {
        for bad in [
            "",
            ".",
            "..",
            "   ",
            " guide.png ",
            "../x.png",
            "a/b.png",
            "a\\b.png",
            "a\0.png",
            "x\n.png",
            "C:escape.png",
            "foo:bar.png",
            "a<b.png",
            "a>b.png",
            "a|b.png",
            "a?b.png",
            "a*b.png",
        ] {
            assert!(validate_filename(bad).is_err(), "{bad:?}");
        }
        assert!(validate_filename("guide-step-1.png").is_ok());
        assert_eq!(filename_for(Some("shot")).unwrap(), "shot.png");
        assert_eq!(filename_for(Some("shot.PNG")).unwrap(), "shot.PNG");
        assert!(filename_for(None).unwrap().ends_with(".png"));
    }

    #[test]
    fn region_validation_and_crop() {
        let frame = RgbaImage::from_pixel(100, 50, image::Rgba([10, 20, 30, 255]));
        let region = NormRect {
            x: 0.1,
            y: 0.2,
            width: 0.5,
            height: 0.5,
        };
        validate_region(region).unwrap();
        let cropped = crop(&frame, Some(region)).unwrap();
        assert_eq!(cropped.dimensions(), (50, 25));
        assert_eq!(crop(&frame, None).unwrap().dimensions(), (100, 50));
        let empty = RgbaImage::new(0, 0);
        assert!(crop(&empty, None).is_err());
        assert!(crop(&empty, Some(region)).is_err());
        for bad in [
            NormRect {
                x: -0.1,
                y: 0.0,
                width: 0.5,
                height: 0.5,
            },
            NormRect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.5,
            },
            NormRect {
                x: 0.8,
                y: 0.0,
                width: 0.5,
                height: 0.5,
            },
            NormRect {
                x: 0.0,
                y: 0.0,
                width: f64::NAN,
                height: 0.5,
            },
        ] {
            assert!(validate_region(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn save_writes_png_inside_directory_only() {
        let dir = tempfile::tempdir().unwrap();
        let frame = RgbaImage::from_pixel(20, 10, image::Rgba([1, 2, 3, 255]));
        let path = save(&frame, dir.path(), Some("guide.png"), None, None).unwrap();
        assert_eq!(path, dir.path().canonicalize().unwrap().join("guide.png"));
        let bytes = fs::read(&path).unwrap();
        let image = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert_eq!(image.dimensions(), (20, 10));
        assert!(save(&frame, dir.path(), Some("guide.png"), None, None).is_err());
        assert!(save(&frame, dir.path(), Some("../escape.png"), None, None).is_err());
        let first = save(&frame, dir.path(), None, None, None).unwrap();
        let second = save(&frame, dir.path(), None, None, None).unwrap();
        assert_ne!(first, second);
        assert!(first.exists() && second.exists());
    }
}
