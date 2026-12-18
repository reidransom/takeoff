use super::{parse_project, read_project, Destination};
use std::{fs, io::Write, path::Path};
use toml_edit::{value, DocumentMut, Item, Key, Table, TableLike};

#[derive(clap::Subcommand)]
pub(crate) enum TargetCommand {
    /// Add a target using an origin with an optional site slug
    Add { name: String, url: String },
    /// Print configured target names
    List,
    /// Rename a target and keep its settings
    Rename { name: String, new_name: String },
    /// Replace the destination, keeping other settings
    SetUrl { name: String, url: String },
    /// Remove a target from this project
    Remove { name: String },
}

impl TargetCommand {
    pub(crate) fn run(self, cwd: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let text = read_project(cwd)?;
        let project = parse_project(&text)?;
        if matches!(self, Self::List) {
            for name in project.takeoff.keys() {
                println!("{name}");
            }
            return Ok(());
        }

        let mut doc = text
            .parse::<DocumentMut>()
            .map_err(|_| "invalid project.toml")?;
        let targets = doc
            .entry("takeoff")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or("expected a [takeoff] table")?;
        self.edit(targets)?;
        let updated = doc.to_string();
        parse_project(&updated)?;

        let path = cwd.join("project.toml");
        let path = if path.is_symlink() {
            path.canonicalize()?
        } else {
            path
        };
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        file.write_all(updated.as_bytes())?;
        if path.try_exists()? {
            file.as_file()
                .set_permissions(fs::metadata(&path)?.permissions())?;
        }
        file.persist(path)?;
        Ok(())
    }

    fn edit(self, targets: &mut dyn TableLike) -> Result<(), String> {
        let vacant = |name: &str| {
            if targets.contains_key(name) {
                return Err(format!("target {name:?} already exists"));
            }
            Ok(())
        };
        match self {
            Self::Add { name, url } => {
                vacant(&name)?;
                Destination::try_from(url.clone())?;
                targets.insert(&name, value(url));
            }
            Self::Rename { name, new_name } => {
                vacant(&new_name)?;
                let old = targets.key(&name).ok_or_else(|| missing(&name))?;
                let key = Key::new(new_name)
                    .with_leaf_decor(old.leaf_decor().clone())
                    .with_dotted_decor(old.dotted_decor().clone());
                let entry = targets.remove(&name).unwrap();
                targets.entry_format(&key).or_insert(entry);
            }
            Self::SetUrl { name, url } => {
                let destination = Destination::try_from(url.clone())?;
                let target = targets.get_mut(&name).ok_or_else(|| missing(&name))?;
                if let Some(settings) = target.as_table_like_mut() {
                    set_string(settings, "url", destination.origin);
                    if let Some(site) = destination.site {
                        set_string(settings, "site", site);
                    } else {
                        settings.remove("site");
                    }
                } else {
                    set_string(targets, &name, url);
                }
            }
            Self::Remove { name } => {
                targets.remove(&name).ok_or_else(|| missing(&name))?;
            }
            Self::List => unreachable!("listing does not edit the project"),
        }
        Ok(())
    }
}

fn missing(name: &str) -> String {
    format!("unknown target {name:?}")
}

fn set_string(table: &mut dyn TableLike, key: &str, text: String) {
    // Replace just the value, keeping the key's formatting and trailing comments.
    let slot = table.entry(key).or_insert(Item::None);
    let mut new = toml_edit::Value::from(text);
    if let Some(old) = slot.as_value() {
        *new.decor_mut() = old.decor().clone();
    }
    *slot = Item::Value(new);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_settings_keep_comments_and_literal_keys_when_edited() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.toml");
        fs::write(
            &path,
            r#"[takeoff]
# keep this note
dev = { branch = 'preview', cdn_base_url = 'https://cdn.example/assets/' } # keep
"#,
        )
        .unwrap();
        TargetCommand::Rename {
            name: "dev".into(),
            new_name: "dev.eu".into(),
        }
        .run(dir.path())
        .unwrap();
        for (url, site) in [
            ("https://example.com/site", Some("site")),
            ("https://example.com", None),
        ] {
            TargetCommand::SetUrl {
                name: "dev.eu".into(),
                url: url.into(),
            }
            .run(dir.path())
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("# keep this note\n\"dev.eu\" = {"));
            assert!(text.contains("} # keep"));
            let settings = parse_project(&text)
                .unwrap()
                .select(Some("dev.eu"))
                .unwrap();
            assert_eq!(settings.url.as_deref(), Some("https://example.com"));
            assert_eq!(settings.site.as_deref(), site);
            assert_eq!(settings.branch.as_deref(), Some("preview"));
            assert_eq!(
                settings.cdn_base_url.as_deref(),
                Some("https://cdn.example/assets/")
            );
        }
    }

    #[test]
    fn adding_to_an_implicit_namespace_preserves_expanded_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.toml");
        let original = "[takeoff.default]\nbranch = 'main'\n[other]\nkey = 'value'\n";
        fs::write(&path, original).unwrap();
        TargetCommand::Add {
            name: "dev".into(),
            url: "https://example.com/dev".into(),
        }
        .run(dir.path())
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(original));
        let project = parse_project(&text).unwrap();
        assert_eq!(
            project.takeoff.into_keys().collect::<Vec<_>>(),
            ["default", "dev"]
        );
    }
}
