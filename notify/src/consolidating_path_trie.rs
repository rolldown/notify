use std::ffi::{OsStr, OsString};
use std::path::{Iter, Path, PathBuf};

const CHILDREN_CONSOLIDATION_THRESHOLD: usize = 10;

/// Retains requested paths so a consolidated root can split after a watch is removed.
#[derive(Debug)]
pub(crate) struct WatchPathTrie {
    root: PathNode,
    consolidate_siblings: bool,
}

impl WatchPathTrie {
    pub(crate) fn new(consolidate_siblings: bool) -> Self {
        Self {
            root: PathNode::default(),
            consolidate_siblings,
        }
    }

    pub(crate) fn add(&mut self, path: &Path) {
        let mut node = &mut self.root;
        for part in path.iter() {
            let index = match node.child_index(part) {
                Ok(index) => index,
                Err(index) => {
                    node.children
                        .insert(index, (part.to_owned(), PathNode::default()));
                    index
                }
            };
            node = &mut node.children[index].1;
        }
        node.requests += 1;
    }

    /// Returns whether the path lost its last request.
    pub(crate) fn remove(&mut self, path: &Path) -> bool {
        self.root.remove_request(&mut path.iter())
    }

    pub(crate) fn roots(&self, max_paths: usize) -> Vec<PathBuf> {
        if self.root.requests == 0 && self.root.children.is_empty() {
            return Vec::new();
        }

        let mut paths = Vec::new();
        self.root.collect_roots(
            self.depth_limit(max_paths),
            self.consolidate_siblings,
            &mut PathBuf::new(),
            &mut paths,
        );
        paths
    }

    fn depth_limit(&self, max_paths: usize) -> usize {
        if max_paths == 0 {
            return usize::MAX;
        }
        let root = &self.root;
        let is_leaf = |node: &PathNode| node.is_watch_root(self.consolidate_siblings);
        let min_depth = root.min_consolidation_depth(is_leaf);
        let mut level = vec![root];
        let mut next_level = Vec::new();
        let mut count = 1;
        let mut depth = 0;
        // Expand one level at a time. If an expansion exceeds the budget, keep
        // the current depth unless the first divergence needs to be protected.
        while !level.is_empty() {
            for node in level.drain(..).filter(|node| !is_leaf(node)) {
                count += node.children.len() - 1;
                if depth >= min_depth && count > max_paths {
                    return depth;
                }
                next_level.extend(node.children.iter().map(|(_, child)| child));
            }
            std::mem::swap(&mut next_level, &mut level);
            depth += 1;
        }
        usize::MAX
    }
}

#[derive(Debug, Default)]
struct PathNode {
    // Sorted by component for binary search.
    children: Vec<(OsString, Self)>,
    requests: usize,
}

impl PathNode {
    fn child_index(&self, name: &OsStr) -> Result<usize, usize> {
        self.children
            .binary_search_by(|(key, _)| key.as_os_str().cmp(name))
    }

    fn remove_request(&mut self, parts: &mut Iter<'_>) -> bool {
        if let Some(part) = parts.next() {
            let index = self.child_index(part).expect("registered watch path");
            let child = &mut self.children[index].1;
            let removed = child.remove_request(parts);
            if child.requests == 0 && child.children.is_empty() {
                self.children.remove(index);
            }
            return removed;
        }

        self.requests = self.requests.checked_sub(1).expect("registered watch path");
        self.requests == 0
    }

    fn is_watch_root(&self, consolidate_siblings: bool) -> bool {
        // A direct child watch root can trigger sibling consolidation. A
        // directory that only leads to deeper roots does not trigger it.
        self.requests > 0
            || (consolidate_siblings
                && self.children.len() >= CHILDREN_CONSOLIDATION_THRESHOLD
                && self
                    .children
                    .iter()
                    .any(|(_, child)| child.is_watch_root(true)))
    }

    /// Find the shallowest depth at which watch roots can be consolidated.
    ///
    /// Follow single-child nodes to the first fork. If any child is still
    /// expandable, protect the fork to keep those subtrees separate. If all
    /// children are leaves, allow consolidation at the fork. A chain ending
    /// in a leaf needs no protection and returns 0.
    ///
    /// For `/a/x/y`, `/a/x/z`, and `/b/w/v`, the first fork is `/` (depth 1).
    /// Return 2 to keep `/a` and `/b` separate.
    ///
    /// For `/root/a/b/file0`, `/root/a/b/file1`, and `/root/a/b/file2`, the
    /// first fork is `/root/a/b` (depth 4). Return 4 so the files can be
    /// consolidated into that directory.
    fn min_consolidation_depth(&self, is_leaf: impl Fn(&Self) -> bool) -> usize {
        let mut node = self;
        let mut depth = 0;
        while !is_leaf(node) {
            match node.children.as_slice() {
                [(_, child)] => {
                    node = child;
                    depth += 1;
                }
                children => {
                    // Check if any child of the branching node has further depth
                    // (i.e., children that are not leaves). If so, the branches represent
                    // distinct subtrees that should be protected from cross-subtree merging.
                    let has_expandable_child = children.iter().any(|(_, child)| !is_leaf(child));
                    if has_expandable_child {
                        return depth + 1;
                    }
                    return depth;
                }
            }
        }
        0
    }

    fn collect_roots(
        &self,
        depth: usize,
        consolidate_siblings: bool,
        path: &mut PathBuf,
        paths: &mut Vec<PathBuf>,
    ) {
        if depth == 0 || self.is_watch_root(consolidate_siblings) {
            paths.push(path.clone());
            return;
        }
        for (name, child) in &self.children {
            path.push(name);
            child.collect_roots(depth - 1, consolidate_siblings, path, paths);
            path.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_paths_retain_shared_and_covered_requests() {
        let mut trie = WatchPathTrie::new(true);
        let parent = Path::new("/root/parent");
        let child = Path::new("/root/parent/child");
        trie.add(parent);
        trie.add(parent);
        trie.add(child);

        assert!(!trie.remove(parent));
        assert_eq!(trie.roots(128), [parent]);
        assert!(trie.remove(parent));
        assert_eq!(trie.roots(128), [child]);
        assert!(trie.remove(child));
        assert_eq!(trie.roots(128), Vec::<PathBuf>::new());
    }

    #[test]
    fn watch_paths_split_sibling_consolidation_after_removals() {
        let mut trie = WatchPathTrie::new(true);
        let parent = Path::new("/root/parent");
        let threshold = CHILDREN_CONSOLIDATION_THRESHOLD;
        let children: Vec<_> = (0..=threshold)
            .map(|index| parent.join(format!("child{index:02}")))
            .collect();
        for child in &children[..threshold] {
            trie.add(child);
        }
        assert_eq!(trie.roots(128), [parent]);

        trie.add(&children[threshold]);
        assert!(trie.remove(&children[0]));
        assert_eq!(trie.roots(128), [parent]);
        assert!(trie.remove(&children[1]));
        assert_eq!(trie.roots(128), children[2..]);
    }

    #[test]
    fn watch_paths_preserve_the_first_divergence_when_limiting_roots() {
        let mut trie = WatchPathTrie::new(true);
        let paths = ["/a/x/y1", "/a/x/y2", "/b/z/w1", "/b/z/w2"].map(Path::new);
        for path in paths {
            trie.add(path);
        }
        assert_eq!(trie.roots(4), paths);
        assert_eq!(trie.roots(2), [Path::new("/a/x"), Path::new("/b/z")]);
        assert_eq!(trie.roots(1), [Path::new("/a"), Path::new("/b")]);

        assert!(trie.remove(paths[0]));
        assert_eq!(trie.roots(3), paths[1..]);
    }

    #[test]
    fn consolidate_no_siblings() {
        for children_consolidation in [true, false] {
            let mut ct = WatchPathTrie::new(children_consolidation);
            ct.add(&PathBuf::from("/a/b"));
            ct.add(&PathBuf::from("/a/c"));
            assert_eq!(
                ct.roots(0),
                vec![PathBuf::from("/a/b"), PathBuf::from("/a/c")]
            );
        }
    }

    #[test]
    fn consolidate_no_siblings2() {
        for children_consolidation in [true, false] {
            let mut ct = WatchPathTrie::new(children_consolidation);
            ct.add(&PathBuf::from("/a/b1"));
            ct.add(&PathBuf::from("/a/b2"));
            assert_eq!(
                ct.roots(0),
                vec![PathBuf::from("/a/b1"), PathBuf::from("/a/b2")]
            );
        }
    }

    #[test]
    fn consolidate_children() {
        for children_consolidation in [true, false] {
            let mut ct = WatchPathTrie::new(children_consolidation);
            ct.add(&PathBuf::from("/a/b"));
            ct.add(&PathBuf::from("/a/b/c"));
            assert_eq!(ct.roots(0), vec![PathBuf::from("/a/b")]);
        }
    }

    #[test]
    fn consolidate_parent() {
        for children_consolidation in [true, false] {
            let mut ct = WatchPathTrie::new(children_consolidation);
            ct.add(&PathBuf::from("/a/b/c"));
            ct.add(&PathBuf::from("/a/b"));
            assert_eq!(ct.roots(0), vec![PathBuf::from("/a/b")]);
        }
    }

    #[test]
    fn consolidate_to_single_parent() {
        let mut cr = WatchPathTrie::new(true);
        for i in 1..=CHILDREN_CONSOLIDATION_THRESHOLD {
            cr.add(&PathBuf::from(format!("/a/b/c{i}")));
        }
        assert_eq!(cr.roots(0), vec![PathBuf::from("/a/b")]);

        let mut cr = WatchPathTrie::new(false);
        for i in 1..=CHILDREN_CONSOLIDATION_THRESHOLD {
            cr.add(&PathBuf::from(format!("/a/b/c{i}")));
        }
        assert!(cr.roots(0).len() > 1);
    }

    #[test]
    fn consolidate_to_single_parent_nested1() {
        let mut cr = WatchPathTrie::new(true);
        for i in 1..CHILDREN_CONSOLIDATION_THRESHOLD {
            cr.add(&PathBuf::from(format!("/a/b/c{i}")));
        }
        for i in 1..=CHILDREN_CONSOLIDATION_THRESHOLD {
            cr.add(&PathBuf::from(format!("/a/b/cc/d{i}")));
        }
        assert_eq!(cr.roots(0), vec![PathBuf::from("/a/b")]);
    }

    #[test]
    fn consolidate_to_single_parent_nested2() {
        let mut cr = WatchPathTrie::new(true);
        cr.add(&PathBuf::from("/a/b/c1"));
        cr.add(&PathBuf::from("/a/b/c2"));
        for i in 1..=CHILDREN_CONSOLIDATION_THRESHOLD {
            cr.add(&PathBuf::from(format!("/a/b/c3/d{i}")));
        }
        assert_eq!(
            cr.roots(0),
            vec![
                PathBuf::from("/a/b/c1"),
                PathBuf::from("/a/b/c2"),
                PathBuf::from("/a/b/c3")
            ]
        );
    }

    #[test]
    fn max_paths_no_consolidation_when_under_limit() {
        let mut ct = WatchPathTrie::new(false);
        ct.add(&PathBuf::from("/a/b"));
        ct.add(&PathBuf::from("/a/c"));
        ct.add(&PathBuf::from("/d/e"));
        assert_eq!(ct.roots(5).len(), 3);
    }

    #[test]
    fn max_paths_consolidates_deepest_first() {
        let mut ct = WatchPathTrie::new(false);
        ct.add(&PathBuf::from("/a/b/c1"));
        ct.add(&PathBuf::from("/a/b/c2"));
        ct.add(&PathBuf::from("/a/b/c3"));
        ct.add(&PathBuf::from("/d/e"));
        ct.add(&PathBuf::from("/f/g"));

        let values = ct.roots(3);
        assert_eq!(values.len(), 3);
        assert!(values.contains(&PathBuf::from("/a/b")));
        assert!(values.contains(&PathBuf::from("/d/e")));
        assert!(values.contains(&PathBuf::from("/f/g")));
    }

    #[test]
    fn max_paths_respects_subtree_roots() {
        // Two distinct subtrees: /a/... and /b/...
        // Even with aggressive consolidation, /a and /b should remain separate
        let mut ct = WatchPathTrie::new(false);
        ct.add(&PathBuf::from("/a/x/y1"));
        ct.add(&PathBuf::from("/a/x/y2"));
        ct.add(&PathBuf::from("/b/z/w1"));
        ct.add(&PathBuf::from("/b/z/w2"));

        let values = ct.roots(2);
        // Consolidates within each subtree but never merges /a and /b into /
        assert_eq!(values.len(), 2);
        assert!(values.contains(&PathBuf::from("/a/x")));
        assert!(values.contains(&PathBuf::from("/b/z")));
    }

    #[test]
    fn max_paths_cannot_consolidate_above_divergence() {
        // Paths diverge at / into /a and /b, each with deeper structure
        // max_paths=1 is impossible to satisfy without going above divergence
        let mut ct = WatchPathTrie::new(false);
        ct.add(&PathBuf::from("/a/x/y"));
        ct.add(&PathBuf::from("/b/z/w"));

        let values = ct.roots(1);
        // Best we can do is /a and /b (2 paths) — can't merge to /
        assert_eq!(values.len(), 2);
        assert!(values.contains(&PathBuf::from("/a")));
        assert!(values.contains(&PathBuf::from("/b")));
    }

    #[test]
    fn max_paths_multi_level_consolidation() {
        let mut ct = WatchPathTrie::new(false);
        ct.add(&PathBuf::from("/a/b/c/d1"));
        ct.add(&PathBuf::from("/a/b/c/d2"));
        ct.add(&PathBuf::from("/a/b/e/f1"));
        ct.add(&PathBuf::from("/a/b/e/f2"));
        ct.add(&PathBuf::from("/x/y"));

        let values = ct.roots(2);
        assert_eq!(values.len(), 2);
        assert!(values.contains(&PathBuf::from("/a/b")));
        assert!(values.contains(&PathBuf::from("/x/y")));
    }

    #[test]
    fn max_paths_large_scale_multiple_roots() {
        let mut ct = WatchPathTrie::new(false);

        for root in ["a", "b", "c", "d"] {
            for i in 0..500 {
                ct.add(&PathBuf::from(format!("/{root}/sub{}/file{i}", i % 10)));
            }
        }

        let values = ct.roots(1024);
        assert!(
            values.len() <= 1024,
            "Expected <= 1024 paths, got {}",
            values.len()
        );
        assert!(values.iter().any(|p| p.starts_with("/a")));
        assert!(values.iter().any(|p| p.starts_with("/b")));
        assert!(values.iter().any(|p| p.starts_with("/c")));
        assert!(values.iter().any(|p| p.starts_with("/d")));
    }

    #[test]
    fn max_paths_single_root_deep() {
        let mut ct = WatchPathTrie::new(false);

        for i in 0..20 {
            ct.add(&PathBuf::from(format!("/root/a/b/file{i}")));
        }

        let values = ct.roots(5);
        assert!(
            values.len() <= 5,
            "Expected <= 5 paths, got {}",
            values.len()
        );
    }

    #[test]
    fn max_paths_none_no_consolidation() {
        let mut ct = WatchPathTrie::new(false);
        for i in 0..100 {
            ct.add(&PathBuf::from(format!("/root/file{i}")));
        }
        assert_eq!(ct.roots(0).len(), 100);
    }
}
