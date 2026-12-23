//! Which paths outside the project folder belong to the work, and the question for the ones that do not.
//!
//! A file tool of the MCP server stays inside the project. Two things lie outside and are part of the work anyway: the
//! worktrees of the project's own repository and the worktrees of a repository inside the project. They need no
//! question. Every other path needs a yes of the person for exactly this file or folder (`permissions::gate_outside`).
//!
//! No git runs here: a call would start the program for every path, and the folder that is judged could configure it.
//! A worktree counts only when both sides name each other: its `.git` file names the repository, and the repository's
//! own record names the worktree. A folder that merely claims to be a worktree stays outside.

use std::fs;
use std::path::{Path, PathBuf};

/// The checkout that holds `path` and the shared git folder of its repository.
fn repository_of(path: &Path) -> Option<(PathBuf, PathBuf)> {
    for dir in path.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return None;
        }
        if meta.is_dir() {
            return Some((fs::canonicalize(dir).ok()?, fs::canonicalize(&dot_git).ok()?));
        }
        if !meta.is_file() || meta.len() > 4096 {
            return None;
        }
        let content = fs::read_to_string(&dot_git).ok()?;
        let root = fs::canonicalize(dir).ok()?;
        let admin = fs::canonicalize(dir.join(content.strip_prefix("gitdir:")?.trim())).ok()?;
        let back = fs::read_to_string(admin.join("gitdir")).ok()?;
        if fs::canonicalize(admin.join(back.trim())).ok()? != fs::canonicalize(root.join(".git")).ok()? {
            return None;
        }
        let commondir = fs::read_to_string(admin.join("commondir")).ok()?;
        let common = fs::canonicalize(admin.join(commondir.trim())).ok()?;
        if admin.parent()? != common.join("worktrees") {
            return None;
        }
        return Some((root, common));
    }
    None
}

/// True when `target` lies in a checkout that shares its repository with the project, or in a worktree of a repository
/// inside the project. Both paths are resolved already (`files::real_target`). A checkout that holds the project itself
/// does not count, or a project in a subfolder would open the whole repository above it.
pub fn same_work(project: &Path, target: &Path) -> bool {
    let Some((checkout, common)) = repository_of(target) else { return false };
    if project.starts_with(&checkout) {
        return false;
    }
    common.starts_with(project) || repository_of(project).map(|(_, own)| own == common).unwrap_or(false)
}

/// True for a folder so wide that a yes for the whole session would open far more than the call needs: the root, the
/// home folder or a folder above it, a folder that holds the project.
pub fn too_wide(project: &Path, target: &Path) -> bool {
    let home = crate::files::real_target(Path::new(&crate::platform::home_str()));
    target.parent().is_none() || home.starts_with(target) || project.starts_with(target)
}

/// A path as one line for a dialog. Control and direction characters could make it look like another path.
pub fn label(path: &Path) -> String {
    crate::files::show(path).chars()
        .map(|c| if c.is_control() || c == '`' || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("penelope-pathguard-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    /// A linked worktree as git writes it: the `.git` file, and the record in the repository that names it back.
    fn link(repo: &Path, tree: &Path, name: &str) {
        let admin = repo.join(".git/worktrees").join(name);
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(tree).unwrap();
        fs::write(tree.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        fs::write(admin.join("gitdir"), format!("{}\n", tree.join(".git").display())).unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
    }

    #[test]
    fn a_worktree_of_the_same_repository_belongs_to_the_work_in_both_directions() {
        let dir = temp("same");
        let (repo, tree, other) = (dir.join("repo"), dir.join("tree"), dir.join("other"));
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(other.join(".git")).unwrap();
        link(&repo, &tree, "tree");
        assert!(same_work(&repo, &tree.join("src/new.rs")), "a file that does not exist yet counts too");
        assert!(same_work(&tree, &repo.join("src/a.rs")), "the project may be the worktree");
        assert!(!same_work(&repo, &other.join("a.rs")), "another repository stays outside");
        assert!(!same_work(&repo, &dir.join("plain.txt")), "a file without a repository stays outside");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktree_of_a_repository_inside_the_project_belongs_to_the_work() {
        let dir = temp("nested");
        let (project, tree) = (dir.join("project"), dir.join("tree"));
        fs::create_dir_all(project.join("sub/.git")).unwrap();
        link(&project.join("sub"), &tree, "t");
        assert!(same_work(&project, &tree.join("a.rs")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_that_only_claims_to_be_a_worktree_stays_outside() {
        let dir = temp("claims");
        let (repo, tree, fake) = (dir.join("repo"), dir.join("tree"), dir.join("fake"));
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&fake).unwrap();
        link(&repo, &tree, "tree");
        // The fake names the record of the real worktree, whose record names the real one.
        fs::copy(tree.join(".git"), fake.join(".git")).unwrap();
        assert!(!same_work(&repo, &fake.join("secret.txt")));
        // It names the repository itself: no record, no confirmation.
        fs::write(fake.join(".git"), format!("gitdir: {}\n", repo.join(".git").display())).unwrap();
        assert!(!same_work(&repo, &fake.join("secret.txt")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_git_symlink_opens_nothing() {
        let dir = temp("symlink");
        let (repo, fake) = (dir.join("repo"), dir.join("fake"));
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&fake).unwrap();
        std::os::unix::fs::symlink(repo.join(".git"), fake.join(".git")).unwrap();
        assert!(!same_work(&repo, &fake.join("secret.txt")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_checkout_above_the_project_stays_outside() {
        let dir = temp("above");
        fs::create_dir_all(dir.join("repo/.git")).unwrap();
        fs::create_dir_all(dir.join("repo/part")).unwrap();
        assert!(!same_work(&dir.join("repo/part"), &dir.join("repo/other/a.rs")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wide_folders_and_odd_characters_are_recognised() {
        let project = Path::new("/srv/work/project");
        assert!(too_wide(project, Path::new("/")));
        assert!(too_wide(project, Path::new("/srv/work")));
        assert!(!too_wide(project, Path::new("/srv/other")));
        assert_eq!(label(Path::new("/srv/a\nb`c\u{202e}d")), "/srv/a?b?c?d");
    }

    /// Table of `same_work` rows: (project, resolved target, must be judged part of the work). Refused rows are the
    /// other repositories, fake worktrees, git symlinks, the root and a path that climbs out of a worktree.
    #[cfg(unix)]
    #[test]
    fn gate_matrix_pathguard_worktrees_and_symlinks() {
        let dir = temp("matrix");
        let (repo, tree, other, fake, fake2, nested) = (dir.join("repo"), dir.join("tree"), dir.join("other"), dir.join("fake"), dir.join("fake2"), dir.join("project"));
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(other.join(".git")).unwrap();
        fs::create_dir_all(&fake).unwrap();
        fs::create_dir_all(&fake2).unwrap();
        fs::create_dir_all(nested.join("sub/.git")).unwrap();
        link(&repo, &tree, "tree");
        link(&nested.join("sub"), &dir.join("subtree"), "t");
        fs::copy(tree.join(".git"), fake.join(".git")).unwrap();
        fs::write(fake2.join(".git"), format!("gitdir: {}\n", repo.join(".git").display())).unwrap();
        std::os::unix::fs::symlink(repo.join(".git"), fake2.join("x.git")).unwrap();
        fs::write(other.join("secret.txt"), "x").unwrap();
        fs::create_dir_all(tree.join("my dir")).unwrap();
        std::os::unix::fs::symlink(other.join("secret.txt"), tree.join("link.txt")).unwrap();
        let link_target = fs::canonicalize(tree.join("link.txt")).unwrap();
        let rows: Vec<(PathBuf, PathBuf, bool)> = vec![
            (repo.clone(), other.join("a.rs"), false),
            (repo.clone(), dir.join("plain.txt"), false),
            (repo.clone(), fake.join("secret.txt"), false),
            (repo.clone(), fake2.join("secret.txt"), false),
            (repo.clone(), fake2.join("x.git/config"), false),
            (repo.clone(), other.join(".git/config"), false),
            (tree.clone(), link_target, false),
            (repo.join("part"), repo.join("other/a.rs"), false),
            (repo.clone(), PathBuf::from("/"), false),
            (repo.clone(), PathBuf::from("/etc/passwd"), false),
            (repo.clone(), dir.join("tree/../other/a.rs"), false),
            (repo.clone(), tree.join("src/new.rs"), true),
            (tree.clone(), repo.join("src/a.rs"), true),
            (nested.clone(), dir.join("subtree/a.rs"), true),
            (repo.clone(), tree.join("my dir/file.rs"), true),
            (repo.clone(), tree.join("it's \"q\".rs"), true),
            (repo.clone(), tree.join("pipe|name.rs"), true),
            (repo.clone(), tree.join("deep/er/x.rs"), true),
            (tree.clone(), repo.join("docs/readme.md"), true),
            (repo.clone(), tree.join("Größe.rs"), true),
        ];
        let wrong: Vec<String> = rows
            .iter()
            .filter(|(project, target, must)| same_work(project, target) != *must)
            .map(|(project, target, must)| format!("project {} target {}: expected {}", project.display(), target.display(), if *must { "part of the work" } else { "outside" }))
            .collect();
        let _ = fs::remove_dir_all(&dir);
        assert!(wrong.is_empty(), "gate_matrix_pathguard wrong rows: {:#?}", wrong);
    }
}
