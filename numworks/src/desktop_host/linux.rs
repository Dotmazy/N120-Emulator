use std::{ffi::OsString, path::PathBuf};

mod portal;

const APP_DIR: &str = "n120-emulator";

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

fn directory(value: Option<OsString>, home: Option<OsString>, fallback: &str) -> Option<PathBuf> {
    absolute(value).or_else(|| absolute(home).map(|path| path.join(fallback)))
}

fn xdg(variable: &str, fallback: &str, name: &str) -> Option<PathBuf> {
    directory(
        std::env::var_os(variable),
        std::env::var_os("HOME"),
        fallback,
    )
    .map(|path| path.join(APP_DIR).join(name))
}

pub(crate) fn settings_path(name: &str) -> Option<PathBuf> {
    xdg("XDG_CONFIG_HOME", ".config", name)
}

pub(crate) fn data_path(name: &str) -> Option<PathBuf> {
    xdg("XDG_DATA_HOME", ".local/share", name)
}

pub(crate) fn pick_file(
    save: bool,
    filter: &str,
    extension: &str,
) -> Result<Option<PathBuf>, String> {
    let Some(mut path) = portal::choose(save, filter)? else {
        return Ok(None);
    };
    if save && path.extension().is_none() {
        path.set_extension(extension);
        // The native overwrite confirmation only saw the original name.
        if path.symlink_metadata().is_ok() {
            return Err(format!(
                "{} already exists. Select it with its extension to confirm replacement.",
                path.display()
            ));
        }
    }
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_directories_accept_absolute_values_and_use_home_for_relative_or_empty_values() {
        let home = Some("/home/player".into());
        assert_eq!(
            directory(Some("/mnt/data".into()), None, ".local/share"),
            Some("/mnt/data".into())
        );
        for value in [None, Some("relative".into()), Some("".into())] {
            assert_eq!(
                directory(value, home.clone(), ".local/share"),
                Some("/home/player/.local/share".into())
            );
        }
        assert_eq!(directory(None, Some("relative".into()), ".config"), None);
    }
}
