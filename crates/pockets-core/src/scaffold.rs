//! Trusted, text-only starter creation. Parents come from the native picker;
//! the frontend provides bounded display text and a single directory slug.
//! Existing destinations are never reused, overwritten, or deleted.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::manifest::{self, Architecture};
use crate::projects::{Project, Store};

include!(concat!(env!("OUT_DIR"), "/basic_pocket.rs"));
include!(concat!(env!("OUT_DIR"), "/example_todo_pocket.rs"));

pub(crate) fn template_file(path: &str) -> Option<&'static str> {
    TEMPLATE_FILES
        .iter()
        .find(|(candidate, _)| *candidate == path)
        .map(|(_, contents)| *contents)
}

pub(crate) fn inputs(name: &str, slug: &str) -> Result<(), String> {
    if name.trim().is_empty()
        || name.chars().count() > 80
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("Choose a project name of 1–80 characters on one line.".into());
    }
    if slug.is_empty()
        || slug.len() > 63
        || !slug.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
    {
        return Err("Folder name must use lowercase letters/numbers separated by single hyphens, at most 63 characters.".into());
    }
    Ok(())
}

pub(crate) fn render(name: &str, slug: &str) -> Result<BTreeMap<String, String>, String> {
    render_from(TEMPLATE_FILES, name, slug)
}

pub(crate) fn render_example_todo(
    name: &str,
    slug: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut files = render_from(EXAMPLE_TODO_TEMPLATE_FILES, name, slug)?;
    if let Some(pockets_md) = template_file("POCKETS.md") {
        files
            .entry("POCKETS.md".to_owned())
            .or_insert_with(|| pockets_md.to_owned());
    }
    Ok(files)
}

fn render_from(
    template_files: &[(&str, &str)],
    name: &str,
    slug: &str,
) -> Result<BTreeMap<String, String>, String> {
    inputs(name, slug)?;
    let arch = Architecture::from_host()?;
    let mut files = BTreeMap::new();
    for (path, source) in template_files {
        let display_name = if *path == "pocket.yaml" {
            serde_json::to_string(name.trim()).map_err(|e| e.to_string())?
        } else {
            name.trim().to_owned()
        };
        let text = source
            .replace("__POCKET_ID__", slug)
            .replace("__POCKET_NAME__", &display_name)
            .replace("__POCKET_ARCH__", arch.as_str());
        if text.contains("__POCKET_") {
            return Err(
                "The starter has an unresolved template value. Choose a different name.".into(),
            );
        }
        files.insert((*path).to_owned(), text);
    }
    let manifest = manifest::parse_manifest(
        files
            .get("pocket.yaml")
            .ok_or("Starter manifest is missing.")?,
    )?;
    manifest.validate_host()?;
    Ok(files)
}

/// Create source and register a linked draft. Failure after directory creation
/// leaves the user's new source in place with explicit recovery instructions.
#[cfg(test)]
pub(crate) fn create(
    store: &Store,
    selected_parent: &Path,
    name: &str,
    slug: &str,
) -> Result<Project, String> {
    create_with_id(store, selected_parent, name, slug, slug)
}

/// Create source in `selected_parent/<folder_name>` using `id` as the Pocket's
/// manifest ID (`metadata.id` and image tag). Allows creating a clean `pocket/`
/// subfolder inside an existing project while keeping the project's own ID.
pub(crate) fn create_with_id(
    store: &Store,
    selected_parent: &Path,
    name: &str,
    id: &str,
    folder_name: &str,
) -> Result<Project, String> {
    inputs(name, id)?;
    inputs(name, folder_name)?;
    let files = render(name, id)?;
    let destination = write_new_folder(
        store,
        selected_parent,
        folder_name,
        files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_bytes())),
    )?;
    crate::development::link(store, None, &destination).map_err(|error| {
        format!(
            "{error} Source was left at {}. Review it, then use Link project to register it.",
            destination.display()
        )
    })
}

/// Create the guided example Todo List Pocket inside `examples_root` (outside
/// Pockets' managed project store) without overwriting existing folders.
pub(crate) fn create_example_todo(
    store: &Store,
    examples_root: &Path,
    name: &str,
    base_slug: &str,
) -> Result<Project, String> {
    inputs(name, base_slug)?;
    std::fs::create_dir_all(examples_root)
        .map_err(|e| format!("Cannot prepare the examples folder: {e}"))?;

    let mut chosen_slug = None;
    for suffix in 1u32..=99 {
        let candidate = if suffix == 1 {
            base_slug.to_owned()
        } else {
            let tag = format!("-{suffix}");
            let max_prefix = 63usize.saturating_sub(tag.len());
            let prefix = base_slug
                .get(..max_prefix)
                .unwrap_or(base_slug)
                .trim_end_matches('-');
            format!("{prefix}{tag}")
        };
        if !examples_root.join(&candidate).exists() {
            chosen_slug = Some(candidate);
            break;
        }
    }
    let slug = chosen_slug.ok_or_else(|| {
        "Too many example Pockets already exist. Delete an older one and try again.".to_owned()
    })?;

    let files = render_example_todo(name, &slug)?;
    let destination = write_new_folder(
        store,
        examples_root,
        &slug,
        files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_bytes())),
    )?;
    crate::development::link(store, None, &destination).map_err(|error| {
        format!(
            "{error} Source was left at {}. Review it, then use Link project to register it.",
            destination.display()
        )
    })
}

/// Write only validated snapshot paths into a newly allocated user folder.
pub(crate) fn write_new_folder<'a>(
    store: &Store,
    selected_parent: &Path,
    slug: &str,
    files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
) -> Result<PathBuf, String> {
    let metadata = std::fs::symlink_metadata(selected_parent)
        .map_err(|e| format!("Cannot read the chosen parent folder: {e}"))?;
    if !metadata.is_dir() {
        return Err("Choose a real parent directory, not a symbolic link.".into());
    }
    let parent = std::fs::canonicalize(selected_parent).map_err(|e| e.to_string())?;
    let destination: PathBuf = parent.join(slug);
    crate::development::reject_managed_folder(store, &destination)?;
    std::fs::create_dir(&destination).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            "That folder already exists. Choose another folder name, or use Link project for existing source.".to_owned()
        } else {
            format!("Cannot create the project folder: {e}")
        }
    })?;
    let result = (|| {
        for (relative, bytes) in files {
            let path = destination.join(relative);
            std::fs::create_dir_all(path.parent().ok_or("Starter path has no parent.")?)
                .map_err(|e| e.to_string())?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|e| e.to_string())?;
            file.write_all(bytes).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    result.map_err(|error: String| {
        format!(
            "{error} Review the partially written source at {} before linking it.",
            destination.display()
        )
    })?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_a_linked_portable_starter_with_safe_name_without_execution() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("my projects");
        std::fs::create_dir(&parent).unwrap();
        let store = Store::new(temp.path().join("app-data/projects"));
        let project = create(&store, &parent, "Alex's \"Tracker\": Δ", "crypto-tracker").unwrap();
        assert_eq!(project.manifest.metadata.name, "Alex's \"Tracker\": Δ");
        assert_eq!(project.manifest.metadata.id, "crypto-tracker");
        assert!(project.installed.is_none());
        assert!(project.built_image_id.is_none());
        let folder = crate::development::folder(&store, &project.id).unwrap();
        assert!(folder.ends_with("my projects/crypto-tracker"));
        assert!(!folder.join("POCKETS_BRIEF.md").exists());
        let agent_instructions = std::fs::read_to_string(folder.join("AGENTS.md")).unwrap();
        assert!(agent_instructions.contains("POCKETS.md"));
        assert!(!agent_instructions.contains("POCKETS_BRIEF.md"));
        assert!(agent_instructions.contains("POCKETS_CHANGES.md"));
        assert!(agent_instructions.contains("https://github.com/runpockets/pockets"));
        let readme = std::fs::read_to_string(folder.join("README.md")).unwrap();
        assert!(readme.contains("https://github.com/runpockets/pockets"));
        assert!(
            std::fs::read_to_string(folder.join(crate::versions::CHANGES_FILE))
                .unwrap()
                .contains("\n- ")
        );
        let runtime_instructions = std::fs::read_to_string(folder.join("POCKETS.md")).unwrap();
        assert!(runtime_instructions.contains("npm test"));
        assert!(runtime_instructions.contains("previewApis"));
        assert!(runtime_instructions.contains("POCKETS_HTTPS_GATEWAY"));
        assert!(runtime_instructions.contains("fetchApi"));
        assert!(runtime_instructions.contains("read-only"));
        assert!(runtime_instructions.contains("lib/cache.js"));
        assert!(runtime_instructions.contains("stale-while-revalidate"));
        assert!(runtime_instructions.contains("https://github.com/runpockets/pockets"));
        assert!(runtime_instructions.contains("LAN & Mobile HTTP Compatibility"));
        assert!(runtime_instructions.contains("window.isSecureContext"));
        assert!(runtime_instructions.contains("crypto.getRandomValues()"));
        assert!(runtime_instructions.contains("document.cookie"));
        assert!(runtime_instructions.contains("SameSite=Lax"));
        assert!(runtime_instructions.contains("X-Forwarded-Proto"));
        assert!(runtime_instructions.contains("error boundary"));
        let basic_report = crate::validate::validate_path(&folder);
        assert!(
            basic_report.ready_to_build,
            "basic starter should validate ready_to_build: {:?}",
            basic_report.errors
        );
        assert!(
            !basic_report
                .warnings
                .iter()
                .any(|w| w.contains("Secure Context")),
            "basic starter should have zero Secure Context warnings: {:?}",
            basic_report.warnings
        );
        let containerfile = std::fs::read_to_string(folder.join("Containerfile")).unwrap();
        assert!(
            crate::hub::audit_containerfile(&containerfile).is_empty(),
            "starter Containerfile should pass Hub security audit"
        );
        let gitignore = std::fs::read_to_string(folder.join(".gitignore")).unwrap();
        assert!(gitignore.contains(".env"));
        assert!(folder.join("lib/cache.js").is_file());
        assert!(folder.join("test/cache.test.js").is_file());
        assert!(folder.join("test/server.test.js").is_file());
        assert!(folder.join(".gitignore").is_file());
        assert!(!folder.join("node_modules").exists());
        assert!(!folder.join("data").exists());
        assert!(!temp.path().join("app-data/ai").exists());
        assert_eq!(
            crate::development::link(&store, None, &folder).unwrap().id,
            project.id
        );
    }

    #[test]
    fn refuses_existing_destinations_bad_inputs_and_managed_locations_without_overwriting() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("app-data/projects"));
        let taken = temp.path().join("taken");
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("keep"), "original").unwrap();
        assert!(create(&store, temp.path(), "Taken", "taken")
            .unwrap_err()
            .contains("already exists"));
        assert_eq!(
            std::fs::read_to_string(taken.join("keep")).unwrap(),
            "original"
        );
        for slug in ["../escape", "bad/name", "bad--name", "Upper", ".", ""] {
            assert!(create(&store, temp.path(), "Name", slug).is_err());
        }
        assert!(create(&store, temp.path(), "Bad\nName", "bad-name").is_err());
        assert!(create(&store, temp.path(), "Bad\u{2028}Name", "bad-name").is_err());
        assert!(render("My __POCKET_CUSTOM__ App", "valid-slug")
            .unwrap_err()
            .contains("unresolved template value"));
        let max_name = "a".repeat(80);
        let max_slug = "a".repeat(63);
        assert!(inputs(&max_name, &max_slug).is_ok());
        assert!(inputs(&"a".repeat(81), &max_slug).is_err());
        assert!(inputs(&max_name, &"a".repeat(64)).is_err());
        std::fs::create_dir_all(store.root()).unwrap();
        assert!(create(&store, store.root(), "Name", "managed").is_err());
        assert!(!store.root().join("managed").exists());
        assert!(store.list().unwrap().is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&taken, temp.path().join("linked")).unwrap();
            assert!(create(&store, temp.path(), "Name", "linked").is_err());
            assert!(create(&store, &temp.path().join("linked"), "Name", "new").is_err());
            assert!(!taken.join("new").exists());
        }
    }

    #[test]
    fn registration_failure_leaves_new_source_available_to_recover_by_linking() {
        let temp = tempfile::tempdir().unwrap();
        let invalid_store = temp.path().join("projects-file");
        std::fs::write(&invalid_store, "keep existing file").unwrap();
        let store = Store::new(invalid_store.clone());
        let error = create(&store, temp.path(), "Recoverable", "recoverable").unwrap_err();
        assert!(error.contains("Source was left at"));
        assert!(error.contains("Link project"));
        assert!(temp.path().join("recoverable/server.js").is_file());
        assert_eq!(
            std::fs::read_to_string(invalid_store).unwrap(),
            "keep existing file"
        );
    }

    #[test]
    fn creates_pocket_in_distinct_subfolder_while_preserving_manifest_id() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("dabn");
        std::fs::create_dir(&repo).unwrap();
        let store = Store::new(temp.path().join("app-data/projects"));

        let project = create_with_id(&store, &repo, "Dabn", "dabn", "pocket").unwrap();
        assert_eq!(project.manifest.metadata.id, "dabn");
        assert_eq!(project.manifest.metadata.name, "Dabn");
        let linked = crate::development::folder(&store, &project.id).unwrap();
        assert!(linked.ends_with("dabn/pocket"));
        assert!(linked.join("pocket.yaml").is_file());
        assert!(linked.join("server.js").is_file());
    }

    #[test]
    fn creates_valid_example_todo_pocket_and_avoids_overwriting_repeats() {
        let temp = tempfile::tempdir().unwrap();
        let examples_root = temp.path().join("app-data/examples");
        let store = Store::new(temp.path().join("app-data/projects"));

        let first =
            create_example_todo(&store, &examples_root, "My todo list", "my-todo-list").unwrap();
        assert_eq!(first.manifest.metadata.name, "My todo list");
        assert_eq!(first.manifest.metadata.id, "my-todo-list");
        assert!(first.installed.is_none());
        let first_dir = crate::development::folder(&store, &first.id).unwrap();
        assert!(first_dir.join("server.js").is_file());
        assert!(first_dir.join("POCKETS.md").is_file());
        assert!(first_dir.join("AGENTS.md").is_file());
        let todo_readme = std::fs::read_to_string(first_dir.join("README.md")).unwrap();
        assert!(todo_readme.contains("https://github.com/runpockets/pockets"));
        let todo_agents = std::fs::read_to_string(first_dir.join("AGENTS.md")).unwrap();
        assert!(todo_agents.contains("https://github.com/runpockets/pockets"));
        let containerfile = std::fs::read_to_string(first_dir.join("Containerfile")).unwrap();
        assert!(
            crate::hub::audit_containerfile(&containerfile).is_empty(),
            "example todo Containerfile should pass Hub security audit"
        );
        let report = crate::validate::validate_path(&first_dir);
        assert!(
            report.ready_to_build,
            "example todo should validate ready_to_build: {:?}",
            report.errors
        );
        assert!(
            !report.warnings.iter().any(|w| w.contains("Secure Context")),
            "example todo should have zero Secure Context warnings: {:?}",
            report.warnings
        );

        let second =
            create_example_todo(&store, &examples_root, "My todo list", "my-todo-list").unwrap();
        assert_eq!(second.manifest.metadata.id, "my-todo-list-2");
        assert_ne!(first.id, second.id);
    }
}
