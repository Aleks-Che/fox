//! Finding and installing the title profile (`docs/title-profile-format.md`),
//! the same way for every process that needs it: the run, and the shader
//! commands whose translations it decides (`victory shaders`, `victory warm`).

use std::path::{Path, PathBuf};

/// The title's executable for `given`: itself, or the one executable in a
/// folder (the launcher and `victory run <folder>` give the folder).
pub(crate) fn executable(given: &Path) -> anyhow::Result<PathBuf> {
    crate::run::title_executable(given)
}

/// The BLAKE3 hash of the file at `path`, read as a stream (an executable is
/// 100 MB and more: it is not read whole for this).
fn hash_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(*hasher.finalize().as_bytes())
}

/// The title profile for `given` (an executable or its folder), if one is
/// there; `None`, with a line, if the executable cannot be found or read.
pub(crate) fn profile_for(given: &Path) -> Option<victory_profile::Profile> {
    let exe = match executable(given) {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("no title profile: {e}");
            return None;
        }
    };
    match hash_file(&exe) {
        Ok(hash) => victory_profile::find(exe.parent(), &hash),
        Err(e) => {
            eprintln!("the executable {} could not be read for its title profile ({e}): none", exe.display());
            None
        }
    }
}

/// Finds and installs the run's title profile for `given`, once a process,
/// before anything asks it.
pub(crate) fn load(given: &Path) {
    victory_profile::install(profile_for(given));
}

/// The BCPack format's table file for the run (it is not part of this
/// repository, `docs/asset-policy.md`): the file `VICTORY_BCPACK_TABLES`
/// names, else the title profile's `bcpack` table (checked against the hash
/// the profile gives); else why there is none. After [`load`].
pub(crate) fn bcpack_tables() -> Result<Vec<u8>, String> {
    if let Some(path) = std::env::var_os("VICTORY_BCPACK_TABLES") {
        let path = PathBuf::from(path);
        return std::fs::read(&path).map_err(|e| format!("the BCPack table file {} (VICTORY_BCPACK_TABLES): {e}", path.display()));
    }
    match victory_profile::get() {
        Some(profile) => profile.table("bcpack").map_err(|e| format!("{e}")),
        None => Err("no BCPack table file: none in a title profile (table \"bcpack\") and VICTORY_BCPACK_TABLES not set; \
                     textures packed with BCPack are not decoded"
            .into()),
    }
}

/// [`load`] for the shader commands: `VICTORY_TITLE_EXE`, else the first
/// folder they are given to search, else the configured title folder.
/// Without any, none.
pub(crate) fn load_configured(paths: &[PathBuf]) {
    // `VICTORY_TITLE_EXE` (the launcher sets it): the executable itself, so
    // that a folder of several needs no guess.
    let given = std::env::var_os("VICTORY_TITLE_EXE")
        .map(PathBuf::from)
        .or_else(|| paths.first().cloned())
        .or_else(|| victory_core::Config::load().ok().and_then(|cfg| cfg.game_dir));
    match given {
        Some(given) => load(&given),
        None => victory_profile::install(None),
    }
}

/// `victory title-profile status|install`, for the launcher: one line each.
pub(crate) fn command(action: crate::ProfileAction) -> anyhow::Result<()> {
    let hashed = |given: &Path| -> anyhow::Result<(PathBuf, [u8; 32])> {
        let exe = executable(given)?;
        let hash = hash_file(&exe).map_err(|e| anyhow::anyhow!("{}: {e}", exe.display()))?;
        Ok((exe, hash))
    };
    match action {
        crate::ProfileAction::Status { exe } => {
            let (exe, hash) = hashed(&exe)?;
            match victory_profile::status(exe.parent(), &hash) {
                victory_profile::Status::Loaded(dir) => println!("loaded {}", dir.display()),
                victory_profile::Status::OtherVersion(dir) => println!("other-version {}", dir.display()),
                victory_profile::Status::Refused(dir, why) => println!("refused {}: {why}", dir.display()),
                victory_profile::Status::NotLoaded => println!("not-loaded"),
            }
        }
        crate::ProfileAction::Install { profile, exe } => {
            let (_, hash) = hashed(&exe)?;
            let base = std::env::var_os("LOCALAPPDATA").ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA is not set"))?;
            let into = PathBuf::from(base).join("foxhound").join("profiles").join(victory_profile::hex_of(&hash));
            match victory_profile::install_file(&profile, &hash, &into) {
                Ok(dir) => println!("loaded {}", dir.display()),
                Err(victory_profile::Refused::Image { .. }) => println!("other-version {}", profile.display()),
                Err(e) => println!("refused {}: {e}", profile.display()),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder given in place of the executable: the profile beside the
    /// executable in it is found, and checked against that executable.
    #[test]
    fn a_folder_finds_the_profile_of_the_executable_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("game.exe");
        std::fs::write(&exe, b"made-up executable bytes").unwrap();
        let hash = blake3::hash(b"made-up executable bytes");
        std::fs::write(dir.path().join(victory_profile::FILE), format!("format = 1\n[image]\nblake3 = \"{}\"\n", hash.to_hex())).unwrap();
        assert_eq!(hash_file(&exe).unwrap(), *hash.as_bytes());
        let found = profile_for(dir.path()).expect("the profile beside the executable");
        assert_eq!(found.image(), hash.as_bytes());
        // Another executable's bytes: refused, so none.
        std::fs::write(&exe, b"other bytes").unwrap();
        assert!(profile_for(dir.path()).is_none() || std::env::var_os("VICTORY_TITLE_PROFILE_DIR").is_some());
    }
}
