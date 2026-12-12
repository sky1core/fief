use std::{
    fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{self, Path, PathBuf},
};

pub fn render_skill(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}")
}

pub fn install_skill(skills_folder: &Path, name: &str, document: &str) -> io::Result<PathBuf> {
    let install = || {
        let skills_folder = path::absolute(skills_folder)?;
        fs::create_dir_all(&skills_folder)?;

        let folder = skills_folder.join(name);
        if let Err(error) = fs::create_dir(&folder) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            let metadata = folder.metadata().map_err(|error| {
                io::Error::new(error.kind(), format!("{}: {error}", folder.display()))
            })?;
            if !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{} is not a directory", folder.display()),
                ));
            }
        }

        let destination = folder.join("SKILL.md");
        let mut temporary = tempfile::NamedTempFile::new_in(&folder)?;
        temporary.write_all(document.as_bytes())?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        temporary
            .persist(&destination)
            .map_err(|error| error.error)?;
        Ok(destination)
    };
    install().map_err(|error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot install skill in {}: {error}",
                skills_folder.display()
            ),
        )
    })
}
