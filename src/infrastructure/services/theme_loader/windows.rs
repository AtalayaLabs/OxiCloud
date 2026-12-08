use super::{BTreeSet, DomainError, File, MAX_THEMES, Path, invalid};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};

pub(super) fn open_root(path: &Path) -> std::io::Result<File> {
    Dir::open_ambient_dir(path, ambient_authority()).map(Dir::into_std_file)
}
pub(super) fn open_child(parent: &File, name: &str, directory: bool) -> std::io::Result<File> {
    let parent = Dir::from_std_file(parent.try_clone()?);
    if directory {
        parent.open_dir_nofollow(name).map(Dir::into_std_file)
    } else {
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        parent
            .open_with(name, &options)
            .map(cap_std::fs::File::into_std)
    }
}
pub(super) fn theme_names(root: &File) -> Result<BTreeSet<String>, DomainError> {
    let root = Dir::from_std_file(root.try_clone().map_err(|e| invalid(e.to_string()))?);
    let entries = root.entries().map_err(|e| invalid(e.to_string()))?;
    let mut names = BTreeSet::new();
    let mut count = 0;
    for entry in entries {
        let entry = entry.map_err(|e| invalid(e.to_string()))?;
        if entry
            .file_type()
            .map_err(|e| invalid(e.to_string()))?
            .is_file()
        {
            continue;
        }
        count += 1;
        if count > MAX_THEMES {
            return Err(invalid("Theme catalogue exceeds 64 entries"));
        }
        names.insert(entry.file_name().into_string().unwrap_or_default());
    }
    Ok(names)
}
