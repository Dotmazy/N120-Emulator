//! Per-project manifests and independent, versioned N120 session files.

use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::desktop::write_file_atomically;

pub(crate) const SESSION: &str = "session.n120";
const MANIFEST: &str = "project.json";
const VERSION: u32 = 1;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Project {
    #[serde(skip)]
    pub directory: PathBuf,
    version: u32,
    pub name: String,
    pub last_opened: u64,
    pub images: [Option<PathBuf>; 4],
    #[serde(default)]
    pub sector3: Option<PathBuf>,
    pub boot_rom: bool,
    pub lcd_id: Option<u32>,
    #[serde(default)]
    pub keyboard_revision: numworks::KeyboardRevision,
    pub respect_backlight: bool,
    pub always_on: bool,
    pub statistics: bool,
    pub autosave: bool,
    #[serde(default)]
    pub periodic_save: bool,
}

impl Project {
    pub fn create(root: &Path, name: &str) -> Result<Self, Box<dyn Error>> {
        let mut project = Self::new(name)?;
        project.directory = reserve_directory(root)?;
        if let Err(error) = project.save() {
            let _ = fs::remove_dir(&project.directory);
            return Err(error);
        }
        Ok(project)
    }

    pub fn import(root: &Path, name: &str, bytes: &[u8]) -> Result<Self, Box<dyn Error>> {
        let calc = numworks::Calculator::load_session(bytes)?;
        let mut project = Self::new(name)?;
        project.boot_rom = calc.boot_mode() == numworks::BootMode::Boot0;
        project.lcd_id = Some(calc.lcd_diagnostics().id);
        project.directory = reserve_directory(root)?;
        project.publish(Some(bytes))
    }

    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            directory: PathBuf::new(),
            version: VERSION,
            name: valid_name(name)?,
            last_opened: now(),
            images: Default::default(),
            sector3: None,
            boot_rom: false,
            lcd_id: None,
            keyboard_revision: Default::default(),
            respect_backlight: true,
            always_on: false,
            statistics: false,
            autosave: true,
            periodic_save: false,
        })
    }

    fn read(directory: PathBuf) -> Result<Self, Box<dyn Error>> {
        let bytes = crate::read_image(&directory.join(MANIFEST), 64 * 1024)?;
        let mut project: Self = serde_json::from_slice(&bytes)?;
        if project.version != VERSION {
            return Err("unsupported project version".into());
        }
        project.name = valid_name(&project.name)?;
        project.directory = directory;
        Ok(project)
    }

    pub fn list(root: &Path) -> Result<(Vec<Self>, Vec<String>), io::Error> {
        let mut projects = Vec::new();
        let mut errors = Vec::new();
        let folders = match fs::read_dir(root) {
            Ok(folders) => folders,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((projects, errors)),
            Err(error) => return Err(error),
        };
        for entry in folders {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry.path().extension().is_none()
                && entry.file_name().to_string_lossy().starts_with("project-")
            {
                match Self::read(entry.path()) {
                    Ok(project) => projects.push(project),
                    Err(_) if !entry.path().join(MANIFEST).exists() => {}
                    Err(error) => {
                        errors.push(format!("{}: {error}", entry.file_name().to_string_lossy()))
                    }
                }
            }
        }
        projects.sort_by(|a, b| {
            b.last_opened
                .cmp(&a.last_opened)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok((projects, errors))
    }

    pub fn session(&self) -> PathBuf {
        self.directory.join(SESSION)
    }

    pub fn mark_opened(&mut self) {
        self.last_opened = now();
    }

    pub fn save(&self) -> Result<(), Box<dyn Error>> {
        write_file_atomically(
            &self.directory.join(MANIFEST),
            &serde_json::to_vec_pretty(self)?,
        )?;
        Ok(())
    }

    pub fn write_checkpoint(
        &self,
        session: Option<numworks::SessionCapture>,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(capture) = session {
            write_file_atomically(&self.session(), &capture.encode()?)?;
        }
        self.save()
    }

    pub fn rename(&mut self, name: &str) -> Result<(), Box<dyn Error>> {
        let next = Self {
            name: valid_name(name)?,
            ..self.clone()
        };
        next.save()?;
        *self = next;
        Ok(())
    }

    pub fn duplicate(&self, root: &Path, name: &str) -> Result<Self, Box<dyn Error>> {
        let mut next = Self {
            name: valid_name(name)?,
            ..self.clone()
        };
        let bytes = if self.session().try_exists()? {
            Some(crate::read_image(
                &self.session(),
                stm32_emulator::snapshot::MAX_FILE_SIZE,
            )?)
        } else {
            None
        };
        next.directory = reserve_directory(root)?;
        next.mark_opened();
        next.publish(bytes.as_deref())
    }

    fn publish(self, bytes: Option<&[u8]>) -> Result<Self, Box<dyn Error>> {
        let result = (|| {
            if let Some(bytes) = bytes {
                write_file_atomically(&self.session(), bytes)?;
            }
            self.save()
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(self.session());
            let _ = fs::remove_dir(&self.directory);
            return Err(error);
        }
        Ok(self)
    }

    pub fn delete(&self) -> Result<(), Box<dyn Error>> {
        // Hide the entry atomically before removing the two owned files.
        let tombstone = self.directory.with_extension("deleted");
        fs::rename(&self.directory, &tombstone)?;
        for name in [MANIFEST, SESSION] {
            match fs::remove_file(tombstone.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        fs::remove_dir(tombstone)?;
        Ok(())
    }
}

fn valid_name(name: &str) -> Result<String, Box<dyn Error>> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err("enter a project name between 1 and 120 characters".into());
    }
    Ok(name.into())
}

fn reserve_directory(root: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    for sequence in 0..100 {
        let directory = root.join(format!(
            "project-{}-{}-{sequence}",
            now(),
            std::process::id()
        ));
        match fs::create_dir(&directory) {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a project directory",
    ))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use numworks::{Calculator, Firmware};
    use stm32_emulator::Width;

    #[test]
    fn project_copies_keep_separate_sessions_and_can_be_renamed_or_removed() {
        let exe = std::env::current_exe().unwrap();
        let root = reserve_directory(exe.parent().unwrap()).unwrap();
        let mut calc = Calculator::boot(&Firmware {
            internal: vec![0, 0, 5, 36, 9, 0, 0, 8, 0xfe, 0xe7],
            lcd_id: Some(numworks::LCD_IDS[1]),
            ..Default::default()
        })
        .unwrap();
        let ram = 0x2400_0100;
        calc.debug_engine_mut()
            .bus_mut()
            .write(ram, Width::Word, 41)
            .unwrap();
        let bytes = calc.save_session().unwrap();
        let mut original = Project::import(&root, "First calculator", &bytes).unwrap();
        assert_eq!(original.lcd_id, Some(numworks::LCD_IDS[1]));
        original.keyboard_revision = numworks::KeyboardRevision::Revised;
        original.sector3 = Some(root.join("sector3.bin"));
        let copy = original.duplicate(&root, "Second calculator").unwrap();
        original.rename("Primary calculator").unwrap();
        calc.debug_engine_mut()
            .bus_mut()
            .write(ram, Width::Word, 123)
            .unwrap();
        write_file_atomically(&original.session(), &calc.save_session().unwrap()).unwrap();
        let load = |project: &Project| {
            let restored = Calculator::load_session(&fs::read(project.session()).unwrap()).unwrap();
            restored.read_memory(ram, Width::Word).unwrap()
        };
        assert_eq!(load(&original), 123);
        assert_eq!(load(&copy), 41);
        assert!(Project::import(&root, "Corrupt session", b"corrupt").is_err());
        let projects = Project::list(&root).unwrap().0;
        assert_eq!(projects.len(), 2);
        assert!(projects.iter().all(|project| {
            project.keyboard_revision == numworks::KeyboardRevision::Revised
                && project.sector3 == Some(root.join("sector3.bin"))
        }));
        copy.delete().unwrap();
        assert_eq!(
            Project::list(&root).unwrap().0[0].name,
            "Primary calculator"
        );
        assert_eq!(load(&original), 123);
        original.delete().unwrap();
        fs::remove_dir(root).unwrap();
    }
}
