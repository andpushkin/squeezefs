//! Our inode numbers and the names that belong to them.
//!
//! An inode belongs to a name, not to an inode number of the filesystem below: compressing a
//! file changes that number, and FAT makes them up. Only hard links are joined by it.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const ROOT: u64 = 1;

/// What the filesystem below says about a name
#[derive(Clone, Copy, Debug)]
pub struct Id {
    pub dev: u64,
    pub ino: u64,
    /// A file with several hard links
    pub linked: bool,
    pub dir: bool,
}

struct Node<T> {
    data: Arc<T>,
    dir: bool,
    /// Parent and name, several for hard links, none for a deleted file that is still open
    links: Vec<(u64, OsString)>,
    children: HashMap<OsString, u64>,
    /// Without regard to case, the name in `children`. Only on filesystems that ignore case.
    folded: HashMap<String, OsString>,
    /// How often the kernel looked it up and did not forget it yet
    lookups: u64,
    pins: AtomicU64,
    /// The key in `linked`
    id: Option<(u64, u64)>,
}

pub struct Tree<T> {
    nodes: HashMap<u64, Node<T>>,
    linked: HashMap<(u64, u64), u64>,
    next: u64,
    ignore_case: bool,
}

fn fold(name: &OsStr) -> String {
    name.to_string_lossy().to_lowercase()
}

impl<T> Tree<T> {
    pub fn new(root: T, ignore_case: bool) -> Tree<T> {
        let mut tree = Tree { nodes: HashMap::new(), linked: HashMap::new(), next: ROOT, ignore_case };
        tree.add_node(root, true);
        tree
    }

    fn add_node(&mut self, data: T, dir: bool) -> u64 {
        let ino = self.next;
        self.next += 1;
        let node = Node {
            data: Arc::new(data),
            dir,
            links: Vec::new(),
            children: HashMap::new(),
            folded: HashMap::new(),
            lookups: 0,
            pins: AtomicU64::new(0),
            id: None,
        };
        self.nodes.insert(ino, node);
        ino
    }

    pub fn count(&self) -> usize {
        self.nodes.len()
    }

    pub fn get(&self, ino: u64) -> Option<Arc<T>> {
        self.nodes.get(&ino).map(|node| node.data.clone())
    }

    /// A parent and name of this inode
    pub fn name(&self, ino: u64) -> Option<(u64, &OsStr)> {
        self.nodes.get(&ino)?.links.first().map(|(parent, name)| (*parent, name.as_os_str()))
    }

    /// Relative to the source directory. `None` for deleted files.
    pub fn path(&self, ino: u64) -> Option<PathBuf> {
        let mut names = Vec::new();
        let mut at = ino;
        while at != ROOT {
            let (parent, name) = self.name(at)?;
            names.push(name);
            at = parent;
        }
        match names.is_empty() {
            true => Some(PathBuf::from(".")),
            false => Some(names.iter().rev().collect()),
        }
    }

    /// The inode and the name we know it by
    fn find(&self, parent: u64, name: &OsStr) -> Option<(u64, OsString)> {
        let node = self.nodes.get(&parent)?;
        if let Some(ino) = node.children.get(name) {
            return Some((*ino, name.to_owned()));
        }
        let known = self.ignore_case.then(|| node.folded.get(&fold(name))).flatten()?;
        Some((*node.children.get(known)?, known.clone()))
    }

    pub fn child(&self, parent: u64, name: &OsStr) -> Option<u64> {
        self.find(parent, name).map(|(ino, _)| ino)
    }

    /// How we spell a name, which can differ in case
    pub fn known_name(&self, parent: u64, name: &OsStr) -> OsString {
        self.find(parent, name).map_or_else(|| name.to_owned(), |(_, known)| known)
    }

    fn attach(&mut self, ino: u64, parent: u64, name: &OsStr) {
        let Some(folder) = self.nodes.get_mut(&parent) else { return };
        folder.children.insert(name.to_owned(), ino);
        if self.ignore_case {
            folder.folded.entry(fold(name)).or_insert_with(|| name.to_owned());
        }
        if let Some(node) = self.nodes.get_mut(&ino) {
            node.links.push((parent, name.to_owned()));
        }
    }

    /// Takes a name away, which must be spelled as we know it.
    fn detach(&mut self, parent: u64, name: &OsStr) -> Option<u64> {
        let folder = self.nodes.get_mut(&parent)?;
        let ino = folder.children.remove(name)?;
        if self.ignore_case && folder.folded.get(&fold(name)).is_some_and(|known| known == name) {
            folder.folded.remove(&fold(name));
        }
        if let Some(node) = self.nodes.get_mut(&ino) {
            node.links.retain(|(p, n)| (*p, n.as_os_str()) != (parent, name));
        }
        Some(ino)
    }

    /// After an inode lost a name or a user: drops it if nobody needs it, and then its parents.
    fn drop_unused(&mut self, ino: u64) {
        let mut check = vec![ino];
        while let Some(ino) = check.pop() {
            let Some(node) = self.nodes.get_mut(&ino) else { continue };
            if node.links.is_empty()
                && let Some(id) = node.id.take()
            {
                // Deleted: the number is free for another file once this one is closed
                self.linked.remove(&id);
            }
            if ino == ROOT || node.lookups > 0 || *node.pins.get_mut() > 0 || !node.children.is_empty() {
                continue;
            }
            for (parent, name) in node.links.clone() {
                self.detach(parent, &name);
                check.push(parent);
            }
            self.nodes.remove(&ino);
        }
    }

    fn set_linked(&mut self, ino: u64, id: Id) {
        if id.linked
            && let Some(node) = self.nodes.get_mut(&ino)
        {
            if let Some(old) = node.id.replace((id.dev, id.ino)) {
                self.linked.remove(&old);
            }
            self.linked.insert((id.dev, id.ino), ino);
        }
    }

    /// The inode for a name that exists below, a new one if we do not know it.
    ///
    /// `same_file` is asked whether a known name that differs only in case is the same file.
    pub fn lookup(
        &mut self,
        parent: u64,
        name: &OsStr,
        id: Id,
        same_file: &dyn Fn(&OsStr) -> bool,
        new: impl FnOnce() -> T,
    ) -> (u64, Arc<T>) {
        let known = self.find(parent, name).filter(|(_, known)| known == name || same_file(known));
        let twin = id.linked.then(|| self.linked.get(&(id.dev, id.ino)).copied()).flatten();
        let ino = match (known, twin) {
            (Some((ino, _)), None) if self.nodes[&ino].dir == id.dir => ino,
            (Some((ino, _)), Some(twin)) if ino == twin => ino,
            (known, twin) => {
                // Changed below without us
                let old = known.and_then(|(_, known)| self.detach(parent, &known));
                let ino = twin.unwrap_or_else(|| self.add_node(new(), id.dir));
                self.attach(ino, parent, name);
                old.inspect(|old| self.drop_unused(*old));
                ino
            }
        };
        self.set_linked(ino, id);
        let node = self.nodes.get_mut(&ino).unwrap();
        node.lookups += 1;
        (ino, node.data.clone())
    }

    pub fn forget(&mut self, ino: u64, lookups: u64) {
        if let Some(node) = self.nodes.get_mut(&ino) {
            node.lookups = node.lookups.saturating_sub(lookups);
            self.drop_unused(ino);
        }
    }

    /// Keeps the inode and its path even if the kernel forgets it.
    pub fn pin(&self, ino: u64) {
        if let Some(node) = self.nodes.get(&ino) {
            node.pins.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn unpin(&mut self, ino: u64) {
        if let Some(node) = self.nodes.get_mut(&ino) {
            let pins = node.pins.get_mut();
            *pins = pins.saturating_sub(1);
            self.drop_unused(ino);
        }
    }

    pub fn unlink(&mut self, parent: u64, name: &OsStr) {
        if let Some((ino, known)) = self.find(parent, name) {
            self.detach(parent, &known);
            self.drop_unused(ino);
        }
    }

    /// A new hard link. Counts as a lookup.
    pub fn link(&mut self, ino: u64, parent: u64, name: &OsStr, id: Id) {
        self.unlink(parent, name);
        self.attach(ino, parent, name);
        self.set_linked(ino, id);
        if let Some(node) = self.nodes.get_mut(&ino) {
            node.lookups += 1;
        }
    }

    pub fn rename(&mut self, parent: u64, name: &OsStr, new_parent: u64, new_name: &OsStr) {
        let from = self.find(parent, name);
        let from_ino = from.as_ref().map(|(ino, _)| *ino);
        let from_link = from.as_ref().map(|(_, known)| (parent, known.clone()));
        let mut replaced = None;
        if let Some((_, known)) = self.find(new_parent, new_name)
            && from_link != Some((new_parent, known.clone()))
        {
            replaced = self.detach(new_parent, &known);
        }
        if let (Some(ino), Some((_, known))) = (from_ino, from_link) {
            self.detach(parent, &known);
            self.attach(ino, new_parent, new_name);
        }
        replaced.inspect(|ino| self.drop_unused(*ino));
    }

    pub fn exchange(&mut self, parent: u64, name: &OsStr, other_parent: u64, other_name: &OsStr) {
        let a = self.find(parent, name).and_then(|(_, known)| self.detach(parent, &known));
        let b = self.find(other_parent, other_name).and_then(|(_, known)| self.detach(other_parent, &known));
        a.inspect(|ino| self.attach(*ino, other_parent, other_name));
        b.inspect(|ino| self.attach(*ino, parent, name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(ino: u64) -> Id {
        Id { dev: 1, ino, linked: false, dir: false }
    }

    fn dir(ino: u64) -> Id {
        Id { dir: true, ..id(ino) }
    }

    fn linked(ino: u64) -> Id {
        Id { linked: true, ..id(ino) }
    }

    fn tree() -> Tree<()> {
        Tree::new((), false)
    }

    /// Looks up a name on a filesystem where different names are different files
    fn add(tree: &mut Tree<()>, parent: u64, name: &str, id: Id) -> u64 {
        tree.lookup(parent, name.as_ref(), id, &|_| false, || ()).0
    }

    fn path(tree: &Tree<()>, ino: u64) -> Option<String> {
        tree.path(ino).map(|path| path.to_str().unwrap().to_string())
    }

    #[test]
    fn root_is_the_source_directory() {
        assert_eq!(path(&tree(), ROOT).unwrap(), ".");
    }

    #[test]
    fn path_follows_directory_rename() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", dir(10));
        let b = add(&mut t, a, "b", dir(11));
        let file = add(&mut t, b, "file", id(12));
        assert_eq!(path(&t, file).unwrap(), "a/b/file");
        t.rename(a, "b".as_ref(), ROOT, "c".as_ref());
        assert_eq!(path(&t, file).unwrap(), "c/file");
        assert_eq!(t.child(a, "b".as_ref()), None);
        assert_eq!(t.child(ROOT, "c".as_ref()), Some(b));
    }

    #[test]
    fn same_name_gives_same_inode() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", id(10));
        assert_eq!(add(&mut t, ROOT, "a", id(10)), a);
        // The file was replaced below by one of our own swaps
        assert_eq!(add(&mut t, ROOT, "a", id(99)), a);
        // But a folder cannot be the same as a file
        assert_ne!(add(&mut t, ROOT, "a", dir(99)), a);
    }

    #[test]
    fn hard_links_share_one_inode() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", linked(10));
        assert_eq!(add(&mut t, ROOT, "b", linked(10)), a);
        t.unlink(ROOT, "a".as_ref());
        assert_eq!(path(&t, a).unwrap(), "b");
        t.unlink(ROOT, "b".as_ref());
        assert_eq!(path(&t, a), None);
        // The number may be given to a new file
        assert_ne!(add(&mut t, ROOT, "c", linked(10)), a);
    }

    #[test]
    fn rename_keeps_hard_links_together() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", linked(10));
        t.rename(ROOT, "a".as_ref(), ROOT, "b".as_ref());
        assert_eq!(add(&mut t, ROOT, "other", linked(10)), a);
    }

    #[test]
    fn link_made_through_us_shares_the_inode() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", id(10));
        t.link(a, ROOT, "b".as_ref(), linked(10));
        assert_eq!(t.child(ROOT, "b".as_ref()), Some(a));
        assert_eq!(add(&mut t, ROOT, "c", linked(10)), a);
    }

    #[test]
    fn reused_lower_number_is_not_confused() {
        // FAT makes up inode numbers, and may give the same one to another file later
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", id(10));
        assert_ne!(add(&mut t, ROOT, "b", id(10)), a);
    }

    #[test]
    fn case_variants_share_one_inode() {
        let mut t = Tree::new((), true);
        let look = |t: &mut Tree<()>, name: &str, same| t.lookup(ROOT, name.as_ref(), id(10), &|_| same, || ()).0;
        let a = look(&mut t, "Name", true);
        assert_eq!(look(&mut t, "nAME", true), a);
        assert_eq!(t.child(ROOT, "NAME".as_ref()), Some(a));
        assert_eq!(path(&t, a).unwrap(), "Name");
        // Alike for us, but the filesystem says these are two files
        assert_ne!(look(&mut t, "NaMe", false), a);
        t.rename(ROOT, "NAME".as_ref(), ROOT, "name".as_ref());
        assert_eq!(path(&t, a).unwrap(), "name");
        t.unlink(ROOT, "Name".as_ref());
        assert_eq!(path(&t, a), None);
    }

    #[test]
    fn case_matters_elsewhere() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", id(10));
        assert_ne!(add(&mut t, ROOT, "A", id(11)), a);
        assert_eq!(t.child(ROOT, "a".as_ref()), Some(a));
    }

    #[test]
    fn rename_over_replaces() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", id(10));
        let b = add(&mut t, ROOT, "b", id(11));
        t.rename(ROOT, "a".as_ref(), ROOT, "b".as_ref());
        assert_eq!(path(&t, a).unwrap(), "b");
        assert_eq!(path(&t, b), None);
        assert!(t.get(b).is_some(), "still open somewhere");
    }

    #[test]
    fn exchange_swaps_names() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", id(10));
        let d = add(&mut t, ROOT, "d", dir(12));
        let b = add(&mut t, d, "b", id(11));
        t.exchange(ROOT, "a".as_ref(), d, "b".as_ref());
        assert_eq!(path(&t, a).unwrap(), "d/b");
        assert_eq!(path(&t, b).unwrap(), "a");
    }

    #[test]
    fn forgotten_nodes_are_dropped() {
        let mut t = tree();
        let d = add(&mut t, ROOT, "d", dir(10));
        let file = add(&mut t, d, "file", id(11));
        add(&mut t, d, "file", id(11));
        t.forget(file, 1);
        assert!(t.get(file).is_some(), "looked up twice");
        // The folder first: it must stay as long as its file
        t.forget(d, 1);
        assert_eq!(path(&t, file).unwrap(), "d/file");
        t.forget(file, 1);
        assert!(t.get(file).is_none());
        assert!(t.get(d).is_none());
        assert_eq!(t.count(), 1, "only the root is left");
    }

    #[test]
    fn pinned_nodes_keep_their_path() {
        let mut t = tree();
        let d = add(&mut t, ROOT, "d", dir(10));
        let file = add(&mut t, d, "file", id(11));
        t.pin(file);
        t.forget(file, 1);
        t.forget(d, 1);
        assert_eq!(path(&t, file).unwrap(), "d/file");
        t.unpin(file);
        assert_eq!(t.count(), 1);
    }

    #[test]
    fn deleted_file_is_dropped_when_forgotten() {
        let mut t = tree();
        let a = add(&mut t, ROOT, "a", id(10));
        t.unlink(ROOT, "a".as_ref());
        assert!(t.get(a).is_some());
        t.forget(a, 1);
        assert!(t.get(a).is_none());
    }

    #[test]
    fn unknown_names_do_no_harm() {
        let mut t = tree();
        t.unlink(ROOT, "x".as_ref());
        t.forget(77, 1);
        let a = add(&mut t, ROOT, "a", id(10));
        // The kernel never looked up x, so only a goes away
        t.rename(ROOT, "x".as_ref(), ROOT, "a".as_ref());
        assert_eq!(path(&t, a), None);
        assert_eq!(t.child(ROOT, "a".as_ref()), None);
    }
}
