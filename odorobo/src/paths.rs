use std::path::Path;

// `Path::parent` gives `""` for a bare file name, which can't be opened or
// created. that means the current directory
pub fn parent_dir(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

#[cfg(test)]
mod tests {
    use super::parent_dir;
    use std::path::Path;

    #[test]
    fn bare_file_name_parent_is_the_current_directory() {
        assert_eq!(parent_dir(Path::new("peer-key")), Some(Path::new(".")));
        assert_eq!(
            parent_dir(Path::new("keys/peer-key")),
            Some(Path::new("keys"))
        );
        assert_eq!(parent_dir(Path::new("/")), None);
    }
}
