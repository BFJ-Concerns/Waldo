//! The order a window's elements are read in, and which of them are listed.
//!
//! A browser's tree holds far more than its window shows: its closed menus,
//! its hidden panels and every page in a background tab, much of it nearer
//! the root than the page being read. So what an application marks as
//! showing is read first, and is listed before the rest.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::ControlFlow,
};

use waldo_protocol::ProtocolError;

use crate::{MAX_TEXT_CHARACTERS, ObjectKey, RawNode, focused_field::EMBEDDED};

/// How many elements a snapshot lists, and how many a walk reads before it
/// leaves hidden ones unread.
pub(crate) const MAX_NODES: usize = 256;
/// How many elements a walk reads where the window shows that many.
pub(crate) const MAX_READS: usize = 1024;

/// How many unread elements within one that an agent can act on are asked for
/// at a time, so that one holding a whole page leaves room for the rest.
const WORD_READS_EACH: usize = 8;

/// What applications name the action that does what a click on an element
/// does, where the element takes the click itself. It is all that tells an
/// element of a page that only listens for a click from plain text. Browsers
/// also list `clickAncestor` on whatever lies within such an element, and
/// Chromium `doDefault` and `showContextMenu` on nearly everything.
const CLICKS: [&str; 10] = [
    "activate", "check", "click", "jump", "open", "press", "select", "switch", "toggle", "uncheck",
];

/// How soon a walk reads the children of a node, soonest first.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Reach {
    /// The children of a node that is showing.
    Showing,
    /// What a drop-down that has focus holds. It is the one being chosen
    /// from, and Chromium lists its choices as hidden even once it is open.
    FocusedChoices,
    /// What any other closed drop-down holds.
    Choices,
    /// The children of a node that is not showing.
    Hidden,
}

impl Reach {
    const ALL: [Self; 4] = [
        Self::Showing,
        Self::FocusedChoices,
        Self::Choices,
        Self::Hidden,
    ];

    /// How soon to read the children of a node in the given AT-SPI states.
    pub(crate) fn of_children(has: impl Fn(&str) -> bool) -> Self {
        if !has("showing") {
            Self::Hidden
        } else if has("expandable") && has("focused") {
            Self::FocusedChoices
        } else if has("expandable") && !has("expanded") {
            Self::Choices
        } else {
            Self::Showing
        }
    }

    /// How many nodes may have been read before one waiting here is left.
    fn limit(self) -> usize {
        match self {
            Self::Showing | Self::FocusedChoices => MAX_READS,
            Self::Choices | Self::Hidden => MAX_NODES,
        }
    }
}

/// What a walk left out of a window's tree.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct LeftOut {
    /// Children of nodes that are showing.
    pub(crate) showing: bool,
    /// Children of closed drop-downs and of hidden nodes.
    pub(crate) hidden: bool,
}

impl LeftOut {
    pub(crate) fn nothing(self) -> bool {
        !self.showing && !self.hidden
    }

    fn note(&mut self, reach: Reach) {
        match reach {
            Reach::Showing => self.showing = true,
            Reach::FocusedChoices | Reach::Choices | Reach::Hidden => self.hidden = true,
        }
    }
}

/// A node waiting in a walk, by its key, with what reading it gave once it has
/// been read.
type Waiting<K, N> = (K, Option<Option<N>>);

/// Visits a tree from its prefetched root, reading the later nodes with
/// `read`: breadth-first through what is showing, then through what is not.
/// `children` gives a node's children and how soon they are read. Neither
/// the visits nor the nodes waiting to be read grow past [`MAX_READS`], and
/// nothing hidden is read once [`MAX_NODES`] have been, save the choices of a
/// drop-down that has focus. Returns what was left
/// out, or, where `visit` breaks the walk off, what had been by then.
/// `read` is given up to `at_once` nodes that are next in one queue, and
/// answers for each in turn. The visits are the same however many that is.
/// A node `read` reports gone is skipped: an element that vanished mid-walk
/// is simply no longer there. Any other read failure ends the walk as an
/// error.
pub(crate) fn walk<K: Clone, N>(
    root: K,
    root_node: N,
    mut at_once: usize,
    mut read: impl FnMut(&[K]) -> Result<Vec<Option<N>>, ProtocolError>,
    children: impl Fn(&N) -> (Reach, &[K]),
    mut visit: impl FnMut(K, N, Reach) -> ControlFlow<()>,
) -> Result<LeftOut, ProtocolError> {
    let mut waiting: [VecDeque<Waiting<K, N>>; 4] = Default::default();
    let mut left_out = LeftOut::default();
    let mut admitted = 1;
    let mut next = Some((root, root_node, Reach::Showing));
    loop {
        if let Some((key, node, reach)) = next.take() {
            let (below, found) = children(&node);
            // The menu a drop-down keeps its choices in is hidden too.
            let below = match reach {
                Reach::FocusedChoices | Reach::Choices => reach,
                Reach::Showing | Reach::Hidden => below,
            };
            let queue = &mut waiting[below as usize];
            let room = below.limit().saturating_sub(admitted + queue.len());
            if found.len() > room {
                left_out.note(below);
            }
            queue.extend(found.iter().take(room).map(|key| (key.clone(), None)));
            if visit(key, node, reach).is_break() {
                return Ok(left_out);
            }
        }
        let Some(reach) = Reach::ALL
            .into_iter()
            .find(|reach| !waiting[*reach as usize].is_empty())
        else {
            return Ok(left_out);
        };
        if admitted >= reach.limit() {
            left_out.note(reach);
            waiting[reach as usize].clear();
            continue;
        }
        let queue = &mut waiting[reach as usize];
        if let Some((_, None)) = queue.front() {
            let many = at_once.min(reach.limit() - admitted).min(queue.len());
            let keys: Vec<K> = queue
                .iter()
                .take(many)
                .map(|(key, _)| key.clone())
                .collect();
            let nodes = match read(&keys) {
                // What shows beneath one hidden node can use up the room for
                // those after it, so one that cannot be read fails the walk
                // only where the walk comes to it.
                Err(_) if reach == Reach::Hidden && many > 1 => {
                    at_once = 1;
                    read(&keys[..1])?
                }
                nodes => nodes?,
            };
            for ((_, read), node) in queue.iter_mut().zip(nodes) {
                *read = Some(node);
            }
        }
        let (key, node) = queue.pop_front().expect("a queue found to hold a node");
        admitted += 1;
        next = node.flatten().map(|node| (key, node, reach));
    }
}

/// Reads on where a walk stopped at [`MAX_READS`], for the words that say what
/// the elements are that an agent can act on and that have none of their own:
/// up to as many elements again. A page can lay a card out in so many that a
/// walk ends above every card's words. The first words within each are looked
/// for before any more of them. `read` is given up to `at_once` nodes, as in
/// [`walk`], and what it gives is added to `visited`.
pub(crate) fn read_for_words(
    visited: &mut Vec<(ObjectKey, RawNode, Reach)>,
    at_once: usize,
    mut read: impl FnMut(&[ObjectKey]) -> Result<Vec<Option<RawNode>>, ProtocolError>,
) -> Result<(), ProtocolError> {
    let mut asked = BTreeSet::new();
    let mut looking_for = LookingFor::FirstWords;
    while asked.len() < MAX_READS {
        let mut unread = Tree::of(visited).unread_words(looking_for, &asked);
        unread.truncate(at_once.min(MAX_READS - asked.len()));
        if unread.is_empty() {
            if looking_for == LookingFor::AllWords {
                break;
            }
            looking_for = LookingFor::AllWords;
            continue;
        }
        let nodes = read(&unread)?;
        asked.extend(unread.iter().cloned());
        for (key, node) in unread.into_iter().zip(nodes) {
            visited.extend(node.map(|node| (key, node, Reach::Showing)));
        }
    }
    Ok(())
}

/// How much is read of the words within an element.
#[derive(Clone, Copy, Eq, PartialEq)]
enum LookingFor {
    FirstWords,
    AllWords,
}

/// The nodes of a walk that a snapshot lists, in the order they were read:
/// all of them up to [`MAX_NODES`], and otherwise first the choices of a
/// drop-down that has focus, then the rest an agent can act on, then the rest
/// that tell it something. Returns with them whether any was dropped.
///
/// Where any is, what would have said which element is which can be among
/// them. So one that an agent can act on and that has no words of its own is
/// given those within it as its text, and an element whose child was dropped
/// has what is listed from within that child in its place.
pub(crate) fn most_useful(
    mut visited: Vec<(ObjectKey, RawNode, Reach)>,
) -> (Vec<(ObjectKey, RawNode)>, bool) {
    let dropped = visited.len() > MAX_NODES;
    if dropped {
        let mut ranked: Vec<_> = visited
            .iter()
            .enumerate()
            .map(|(place, (_, node, reach))| (use_to_an_agent(place, node, *reach), place))
            .collect();
        ranked.sort_unstable();
        let mut kept = vec![false; visited.len()];
        for (_, place) in &ranked[..MAX_NODES] {
            kept[*place] = true;
        }
        let tree = Tree::of(&visited);
        let texts: Vec<_> = (0..visited.len())
            .map(|place| kept[place].then(|| tree.text_from_within(place)).flatten())
            .collect();
        let children = tree.children_kept(&kept);
        for (((_, node, _), text), children) in visited.iter_mut().zip(texts).zip(children) {
            node.text = text.or(node.text.take());
            node.children = children;
        }
        let mut kept = kept.into_iter();
        visited.retain(|_| kept.next().unwrap_or(false));
    }
    let listed = visited
        .into_iter()
        .map(|(key, node, _)| (key, node))
        .collect();
    (listed, dropped)
}

/// What a walk read, with where each node is in it. A node comes before its
/// children, and what an application lists as a child of something within it
/// is passed over.
struct Tree<'a> {
    visited: &'a [(ObjectKey, RawNode, Reach)],
    places: BTreeMap<&'a ObjectKey, usize>,
}

impl<'a> Tree<'a> {
    fn of(visited: &'a [(ObjectKey, RawNode, Reach)]) -> Self {
        let places = visited
            .iter()
            .enumerate()
            .map(|(place, (key, _, _))| (key, place))
            .collect();
        Self { visited, places }
    }

    fn node(&self, place: usize) -> &'a RawNode {
        &self.visited[place].1
    }

    /// The places of the children of the node at `place` that were read.
    fn children(&self, place: usize) -> impl Iterator<Item = usize> {
        self.node(place)
            .children
            .iter()
            .filter_map(|child| self.places.get(child).copied())
            .filter(move |child| *child > place)
    }

    /// For each node, those of `kept` that are its children or lie nearest
    /// within a child that is not. Each is given to one node alone.
    fn children_kept(&self, kept: &[bool]) -> Vec<Vec<ObjectKey>> {
        let mut nearest: Vec<Vec<ObjectKey>> = vec![Vec::new(); self.visited.len()];
        for place in (0..self.visited.len()).rev() {
            let mut children = Vec::new();
            for child in self.children(place) {
                if kept[child] {
                    children.push(self.visited[child].0.clone());
                } else {
                    children.append(&mut nearest[child]);
                }
            }
            nearest[place] = children;
        }
        nearest
    }

    /// The text of the node at `place` with the words within it, where an
    /// agent can act on it and it has no name and either no text or one that
    /// something is embedded in.
    fn text_from_within(&self, place: usize) -> Option<String> {
        let node = self.node(place);
        if !needs_words(node) {
            return None;
        }
        let mut words = Words::default();
        self.read_within(place, &mut words);
        Some(words.0).filter(|words| !words.is_empty())
    }

    /// The elements to read next for the words within those an agent can act
    /// on, each once and none of `asked`.
    fn unread_words(&self, looking_for: LookingFor, asked: &BTreeSet<ObjectKey>) -> Vec<ObjectKey> {
        let mut unread = Vec::new();
        let mut found = BTreeSet::new();
        let listable = (0..self.visited.len())
            .filter(|place| {
                let node = self.node(*place);
                node.is("showing") && needs_words(node)
            })
            .take(MAX_NODES);
        for place in listable {
            let mut within = Vec::new();
            let _ = self.look_within(place, looking_for, asked, &mut within);
            unread.extend(within.into_iter().filter(|key| found.insert(key.clone())));
        }
        unread
    }

    /// Adds to `unread` what is to be read next within the node at `place`, in
    /// the order of its words, and breaks off once that is enough.
    fn look_within(
        &self,
        place: usize,
        looking_for: LookingFor,
        asked: &BTreeSet<ObjectKey>,
        unread: &mut Vec<ObjectKey>,
    ) -> ControlFlow<()> {
        for key in &self.node(place).children {
            let Some(&child) = self.places.get(key) else {
                if !asked.contains(key) {
                    unread.push(key.clone());
                    if looking_for == LookingFor::FirstWords || unread.len() == WORD_READS_EACH {
                        return ControlFlow::Break(());
                    }
                }
                continue;
            };
            let node = self.node(child);
            if child <= place || !node.is("showing") {
                continue;
            }
            if has_words(node) && looking_for == LookingFor::FirstWords {
                return ControlFlow::Break(());
            }
            if !speaks_for_itself(node) {
                self.look_within(child, looking_for, asked, unread)?;
            }
        }
        ControlFlow::Continue(())
    }

    /// Adds the words of what the node at `place` holds, in their order.
    fn read_within(&self, place: usize, words: &mut Words) {
        let node = self.node(place);
        let mut children = self
            .children(place)
            .filter(|child| self.node(*child).is("showing") || !node.is("showing"));
        let Some(text) = &node.text else {
            for child in children {
                if words.are_enough() {
                    return;
                }
                self.read(child, words);
            }
            return;
        };
        for (index, part) in text.split(EMBEDDED).enumerate() {
            if index > 0 {
                // Chromium lists the text itself among the children too.
                let embedded = children.find(|child| self.node(*child).role != "static");
                if let Some(child) = embedded {
                    self.read(child, words);
                }
            }
            words.add(part);
        }
    }

    /// Adds the words of the node at `place`, its name where it has one.
    fn read(&self, place: usize, words: &mut Words) {
        match &self.node(place).name {
            Some(name) => words.add(name),
            None => self.read_within(place, words),
        }
    }
}

/// Words from one element after another, up to as many characters as a
/// snapshot gives of a text.
#[derive(Default)]
struct Words(String);

impl Words {
    fn add(&mut self, text: &str) {
        for word in text.split_whitespace() {
            if self.are_enough() {
                return;
            }
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            let room = MAX_TEXT_CHARACTERS.saturating_sub(self.0.chars().count());
            self.0.extend(word.chars().take(room));
        }
    }

    fn are_enough(&self) -> bool {
        self.0.chars().count() >= MAX_TEXT_CHARACTERS
    }
}

fn has_words(node: &RawNode) -> bool {
    node.name.is_some() || node.text.is_some()
}

/// Whether the words `node` has are all of those within it.
fn speaks_for_itself(node: &RawNode) -> bool {
    let whole = |text: &String| !text.contains(EMBEDDED);
    node.name.is_some() || node.text.as_ref().is_some_and(whole)
}

/// Whether `node` is one that an agent can act on and that says what it is only
/// by the words within it.
fn needs_words(node: &RawNode) -> bool {
    // What a field holds is given as it holds it.
    let field = node.is("editable") && node.text.is_some();
    takes_actions(node) && !field && !speaks_for_itself(node)
}

fn takes_click(node: &RawNode) -> bool {
    node.actions.iter().any(|action| {
        CLICKS
            .iter()
            .any(|click| click.eq_ignore_ascii_case(action))
    })
}

/// Whether an agent can act on `node`.
fn takes_actions(node: &RawNode) -> bool {
    [
        "focusable",
        "selectable",
        "checkable",
        "editable",
        "expandable",
    ]
    .into_iter()
    .any(|state| node.is(state))
        || takes_click(node)
}

/// How a node ranks for listing, the most useful lowest.
fn use_to_an_agent(place: usize, node: &RawNode, reach: Reach) -> u8 {
    let takes_actions = takes_actions(node);
    let showing = node.is("showing");
    if place == 0 || node.focused {
        0
    } else if takes_actions && reach == Reach::FocusedChoices {
        1
    } else if takes_actions && showing {
        2
    } else if showing && has_words(node) {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use std::ops::ControlFlow;

    use waldo_protocol::ProtocolError;

    use super::{LeftOut, MAX_NODES, MAX_READS, Reach, most_useful, read_for_words, walk};
    use crate::{ObjectKey, RawNode};

    /// A tree given as each node's reach and children, and what a walk of it
    /// visited, read and left out.
    fn walked(tree: &[(Reach, Vec<usize>)]) -> (Vec<usize>, usize, LeftOut) {
        let one_by_one = walked_reading(tree, 1);
        for at_once in [2, 7, MAX_READS] {
            let (visited, reads, left_out) = walked_reading(tree, at_once);
            assert_eq!((&visited, left_out), (&one_by_one.0, one_by_one.2));
            assert_eq!(reads, one_by_one.1, "{at_once} at once");
        }
        one_by_one
    }

    fn walked_reading(
        tree: &[(Reach, Vec<usize>)],
        at_once: usize,
    ) -> (Vec<usize>, usize, LeftOut) {
        let mut visited = Vec::new();
        let mut reads = 0;
        let left_out = walk(
            0_usize,
            tree[0].clone(),
            at_once,
            |keys| {
                assert!(keys.len() <= at_once);
                reads += keys.len();
                Ok(keys.iter().map(|key| Some(tree[*key].clone())).collect())
            },
            |node: &(Reach, Vec<usize>)| (node.0, node.1.as_slice()),
            |key, _, _| {
                visited.push(key);
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        (visited, reads, left_out)
    }

    fn leaves(tree: &mut Vec<(Reach, Vec<usize>)>, count: usize) -> Vec<usize> {
        let first = tree.len();
        tree.resize(first + count, (Reach::Showing, Vec::new()));
        (first..first + count).collect()
    }

    #[test]
    fn what_is_showing_is_read_before_hidden_elements_nearer_the_root() {
        // The root holds a hidden panel of 1000, a drop-down of two, and a
        // page two levels down.
        let mut tree = vec![
            (Reach::Showing, vec![1, 2, 3]),
            (Reach::Hidden, Vec::new()),
            (Reach::Choices, Vec::new()),
            (Reach::Showing, vec![4]),
            (Reach::Showing, Vec::new()),
        ];
        tree[1].1 = leaves(&mut tree, 1000);
        tree[2].1 = leaves(&mut tree, 2);
        tree[4].1 = leaves(&mut tree, 5);
        let (visited, reads, left_out) = walked(&tree);

        assert_eq!(visited[..5], [0, 1, 2, 3, 4]);
        assert_eq!(visited[5..10], tree[4].1);
        assert_eq!(visited[10..12], tree[2].1);
        assert_eq!(visited[12..], tree[1].1[..MAX_NODES - 12]);
        assert_eq!(reads, MAX_NODES - 1);
        assert_eq!(
            left_out,
            LeftOut {
                showing: false,
                hidden: true
            }
        );
    }

    #[test]
    fn a_walk_stops_at_each_limit_and_says_what_it_left_out() {
        for (reach, limit) in [
            (Reach::Showing, MAX_READS),
            (Reach::FocusedChoices, MAX_READS),
            (Reach::Choices, MAX_NODES),
            (Reach::Hidden, MAX_NODES),
        ] {
            for (count, cut) in [(limit - 1, false), (limit, true)] {
                let mut tree = vec![(reach, Vec::new())];
                tree[0].1 = leaves(&mut tree, count);
                let (visited, reads, left_out) = walked(&tree);
                assert_eq!(visited.len(), limit, "{reach:?} {count}");
                assert_eq!(reads, limit - 1);
                assert_eq!(left_out.nothing(), !cut);
                assert_eq!(left_out.showing, cut && reach == Reach::Showing);
            }
        }
    }

    #[test]
    fn hidden_elements_are_left_unread_once_the_window_shows_as_many_as_are_listed() {
        let mut tree = vec![(Reach::Showing, vec![1]), (Reach::Hidden, Vec::new())];
        tree[1].1 = leaves(&mut tree, 3);
        let showing = leaves(&mut tree, MAX_NODES);
        tree[0].1.extend(showing);
        let (visited, _, left_out) = walked(&tree);
        assert_eq!(visited.len(), MAX_NODES + 2);
        assert!(left_out.hidden && !left_out.showing);
    }

    #[test]
    fn a_focused_drop_down_gives_its_choices_through_its_hidden_menu() {
        // The page shows as many elements as are listed, and a drop-down
        // whose menu is hidden.
        for (reach, listed) in [(Reach::FocusedChoices, true), (Reach::Choices, false)] {
            let mut tree = vec![
                (Reach::Showing, vec![1]),
                (reach, vec![2]),
                (Reach::Hidden, vec![3]),
                (Reach::Hidden, Vec::new()),
            ];
            let showing = leaves(&mut tree, MAX_NODES);
            tree[0].1.extend(showing);
            let (visited, _, _) = walked(&tree);
            assert_eq!(visited.contains(&3), listed, "{reach:?}");
        }
    }

    #[test]
    fn a_walk_broken_off_reads_no_further() {
        let mut reads = 0;
        let left_out = walk(
            0_usize,
            (1..=10).collect::<Vec<_>>(),
            1,
            |_| {
                reads += 1;
                Ok(vec![Some(Vec::new())])
            },
            |children: &Vec<usize>| (Reach::Showing, children.as_slice()),
            |key, _, _| {
                if key == 3 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
        .unwrap();
        assert!(left_out.nothing());
        assert_eq!(reads, 3);
    }

    #[test]
    fn what_is_showing_beneath_a_hidden_element_is_visited_at_once_however_many_are_read_together()
    {
        let tree = [
            (Reach::Showing, vec![1, 2, 3]),
            (Reach::Hidden, vec![4, 5]),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, vec![6]),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, Vec::new()),
        ];
        assert_eq!(walked(&tree).0, [0, 1, 2, 3, 4, 6, 5]);
    }

    #[test]
    fn a_hidden_element_that_cannot_be_read_fails_only_a_walk_that_comes_to_it() {
        let mut tree = vec![
            (Reach::Hidden, vec![1, 2]),
            (Reach::Showing, Vec::new()),
            (Reach::Showing, Vec::new()),
        ];
        for (showing, comes_to_it) in [(MAX_NODES, false), (3, true)] {
            tree.truncate(3);
            tree[1].1 = leaves(&mut tree, showing);
            let visits = |at_once| {
                let mut visited = 0;
                walk(
                    0_usize,
                    tree[0].clone(),
                    at_once,
                    |keys| {
                        if keys.contains(&2) {
                            return Err(ProtocolError::backend_failure("unanswered", true));
                        }
                        Ok(keys.iter().map(|key| Some(tree[*key].clone())).collect())
                    },
                    |node: &(Reach, Vec<usize>)| (node.0, node.1.as_slice()),
                    |_, _, _| {
                        visited += 1;
                        ControlFlow::Continue(())
                    },
                )
                .ok()
                .map(|_| visited)
            };
            let expected = (!comes_to_it).then_some(showing + 2);
            assert_eq!([visits(1), visits(128)], [expected; 2]);
        }
    }

    #[test]
    fn a_drop_down_is_read_sooner_once_it_is_focused_or_open() {
        let reach = |states: &[&str]| Reach::of_children(|state| states.contains(&state));
        assert_eq!(reach(&["showing", "expandable"]), Reach::Choices);
        assert_eq!(
            reach(&["showing", "expandable", "focused"]),
            Reach::FocusedChoices
        );
        assert_eq!(
            reach(&["showing", "expandable", "focused", "expanded"]),
            Reach::FocusedChoices
        );
        assert_eq!(
            reach(&["showing", "expandable", "expanded"]),
            Reach::Showing
        );
        assert_eq!(reach(&["showing"]), Reach::Showing);
        assert_eq!(reach(&["expandable", "focused"]), Reach::Hidden);
    }

    #[test]
    fn a_long_list_keeps_what_an_agent_can_act_on_then_what_it_can_read() {
        let node = |place: usize, name: Option<&str>, states: &[&str]| {
            let raw = RawNode {
                accessible_id: None,
                role: "static".into(),
                name: name.map(str::to_owned),
                value: None,
                text: None,
                states: states.iter().map(|state| (*state).to_owned()).collect(),
                bounds: None,
                actions: Vec::new(),
                children: Vec::new(),
                focused: states.contains(&"focused"),
            };
            let key = ObjectKey {
                name: ":1.7".into(),
                path: format!("/{place}"),
            };
            let reach = if states.contains(&"selectable") {
                Reach::FocusedChoices
            } else {
                Reach::Showing
            };
            (key, raw, reach)
        };
        let mut visited = vec![node(0, None, &[])];
        for place in 1..=MAX_NODES {
            visited.push(node(place, None, &["showing"]));
        }
        let words = visited.len();
        visited.push(node(words, Some("words"), &["showing"]));
        visited.push(node(words + 1, None, &["showing", "focusable"]));
        visited.push(node(words + 2, Some("choice"), &["selectable"]));
        visited.push(node(words + 3, None, &["focused"]));
        visited.push(node(words + 4, Some("hidden"), &["focusable"]));

        let (listed, dropped) = most_useful(visited);
        let listed: Vec<_> = listed.into_iter().map(|(key, _)| key.path).collect();
        assert!(dropped);
        assert_eq!(listed.len(), MAX_NODES);
        assert_eq!(listed[0], "/0");
        let expected: Vec<_> = (words..words + 4)
            .map(|place| format!("/{place}"))
            .collect();
        assert_eq!(listed[MAX_NODES - 4..], expected);

        // What only lists a click is kept, and not what lies within it or lists
        // what Chromium does of everything.
        let listing = |place, action: &str| {
            let (key, mut raw, reach) = node(place, Some("words"), &["showing"]);
            raw.actions = vec![action.to_owned(), "showContextMenu".to_owned()];
            (key, raw, reach)
        };
        let mut visited = vec![node(0, None, &[])];
        for place in 1..=MAX_NODES {
            let action = ["clickAncestor", "doDefault"][place % 2];
            visited.push(listing(place, action));
        }
        visited.push(listing(MAX_NODES + 1, "click"));
        visited.push(listing(MAX_NODES + 2, "Press"));
        let (listed, _) = most_useful(visited);
        let last: Vec<_> = listed[MAX_NODES - 2..]
            .iter()
            .map(|(key, _)| key.path.clone())
            .collect();
        assert_eq!(last, [257, 258].map(|place| format!("/{place}")));

        // The choices of the drop-down being used outlast a page of links.
        let mut visited = vec![node(0, None, &[])];
        visited.extend((1..=MAX_NODES).map(|place| node(place, None, &["showing", "focusable"])));
        visited.push(node(MAX_NODES + 1, Some("choice"), &["selectable"]));
        let (listed, _) = most_useful(visited);
        assert_eq!(listed.last().unwrap().0.path, format!("/{}", MAX_NODES + 1));

        let (listed, dropped) = most_useful(vec![node(0, None, &[]), node(1, None, &[])]);
        assert_eq!((listed.len(), dropped), (2, false));
    }

    fn key(place: usize) -> ObjectKey {
        ObjectKey {
            name: ":1.7".into(),
            path: format!("/{place}"),
        }
    }

    /// An element that shows, with its text, where it has one, and children.
    fn shown(text: Option<&str>, action: &str, children: &[usize]) -> RawNode {
        RawNode {
            accessible_id: None,
            role: "section".into(),
            name: None,
            value: None,
            text: text.map(str::to_owned),
            states: vec!["showing".into()],
            bounds: None,
            actions: vec![action.to_owned()],
            children: children.iter().copied().map(key).collect(),
            focused: false,
        }
    }

    /// A page of `cards` that only listen for a click. Each holds a picture, a
    /// wrapper about its words, and a button. A tree's place is its key.
    fn page_of_cards(cards: usize) -> Vec<RawNode> {
        const EACH: usize = 5;
        let first = |card: usize| 1 + card * EACH;
        let all: Vec<_> = (0..cards).map(first).collect();
        let mut page = vec![shown(None, "", &all)];
        for card in 0..cards {
            let at = first(card);
            let words = format!("Card {card} \u{fffc}");
            page.extend([
                shown(None, "click", &[at + 1, at + 2, at + 4]),
                shown(None, "clickAncestor", &[]),
                shown(None, "clickAncestor", &[at + 3]),
                shown(Some(&words), "clickAncestor", &[]),
                shown(Some("Buy"), "press", &[]),
            ]);
        }
        page
    }

    fn visited(
        page: &[RawNode],
        places: impl IntoIterator<Item = usize>,
    ) -> Vec<(ObjectKey, RawNode, Reach)> {
        places
            .into_iter()
            .map(|place| (key(place), page[place].clone(), Reach::Showing))
            .collect()
    }

    #[test]
    fn a_cut_list_says_what_each_element_to_click_is_and_what_it_holds() {
        let page = page_of_cards(120);
        let (listed, dropped) = most_useful(visited(&page, 0..page.len()));
        assert!(dropped);
        assert_eq!(listed.len(), MAX_NODES);
        let cards: Vec<_> = listed
            .iter()
            .filter(|(_, node)| node.actions == ["click"])
            .collect();
        assert_eq!(cards.len(), 120);
        for (card, (at, node)) in cards.into_iter().enumerate() {
            assert_eq!(node.text, Some(format!("Card {card} Buy")));
            // Its button is its own, and its words where there was room.
            let place = 1 + card * 5;
            assert_eq!(*at, key(place));
            let words = key(place + 3);
            let mut held = vec![key(place + 4)];
            if listed.iter().any(|(listed, _)| *listed == words) {
                held.insert(0, words);
            }
            assert_eq!(node.children, held);
        }

        // A list that holds everything is left as the application gives it.
        let page = page_of_cards(3);
        let (listed, dropped) = most_useful(visited(&page, 0..page.len()));
        assert!(!dropped);
        assert!(
            listed.iter().zip(&page).all(|((_, node), page)| {
                node.text == page.text && node.children == page.children
            })
        );
    }

    #[test]
    fn a_field_and_what_is_named_keep_their_own_words() {
        let mut page = vec![shown(None, "", &[1, 3, 5])];
        page.extend([
            shown(Some("see \u{fffc} now"), "click", &[2]),
            shown(Some("this"), "jump", &[]),
            shown(Some("see \u{fffc} now"), "activate", &[4]),
            shown(Some("that"), "jump", &[]),
            shown(None, "press", &[6]),
            shown(Some("hidden"), "", &[]),
        ]);
        page[3].states.push("editable".into());
        page[6].states.clear();
        page.extend((0..MAX_NODES).map(|_| shown(None, "", &[])));
        let (listed, _) = most_useful(visited(&page, 0..page.len()));
        let text = |place| {
            let node = listed.iter().find(|(listed, _)| *listed == key(place));
            node.and_then(|(_, node)| node.text.clone())
        };
        assert_eq!(text(1).as_deref(), Some("see this now"));
        assert_eq!(text(3).as_deref(), Some("see \u{fffc} now"));
        assert_eq!(text(5), None);
    }

    #[test]
    fn words_a_walk_ended_above_are_read_for_every_card_before_more_of_any() {
        let page = page_of_cards(120);
        let read_on = |cards: usize, room: usize| {
            let tops = (0..=cards * 5).filter(|place| *place == 0 || place % 5 == 1);
            let mut walked = visited(&page, tops);
            let mut reads = 0;
            read_for_words(&mut walked, room, |keys| {
                assert!(keys.len() <= room);
                reads += keys.len();
                Ok(keys
                    .iter()
                    .map(|key| Some(page[key.path[1..].parse::<usize>().unwrap()].clone()))
                    .collect())
            })
            .unwrap();
            (walked, reads)
        };
        // A picture, a wrapper and the words of each, and then its button.
        let (walked, reads) = read_on(120, 128);
        assert_eq!(reads, 480);
        let places: Vec<usize> = walked[121..]
            .iter()
            .map(|(key, _, _)| key.path[1..].parse().unwrap())
            .collect();
        assert!(places[..360].iter().all(|place| place % 5 != 0));
        assert!(places[360..].iter().all(|place| place % 5 == 0));

        // One that has gone is not asked for again.
        let mut walked = visited(&page, [0, 1]);
        let mut reads = 0;
        read_for_words(&mut walked, 128, |keys| {
            reads += keys.len();
            Ok(vec![None; keys.len()])
        })
        .unwrap();
        assert_eq!((reads, walked.len()), (3, 2));
    }
}
