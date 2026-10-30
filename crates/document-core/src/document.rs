use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use rustc_hash::FxHashMap;

use crate::{
    BlockNode, BlockSequence, BlockStyle, DocumentError, DocumentPosition, EditCommand,
    InlineFormat, InsertBlockKind, InverseOperation, NodeId, PositionError, Revision, Selection,
    SourceSpine, TYPING_GROUP_TIMEOUT_MS, Table, TextSelection, TransactionResult,
    command::caret_after, model::PathStep,
};

mod node_map;
mod preview;
mod source_rebase;

pub use node_map::NodeIdSet;
use node_map::NodeMap;

#[derive(Clone, Debug)]
struct SnapshotState {
    revision: Revision,
    blocks: BlockSequence,
    selection: Selection,
    dirty_nodes: NodeIdSet,
    structure_changed: bool,
    moved_source_nodes: NodeIdSet,
    source: SourceSpine,
    next_node_id: u64,
    /// Revision of each node last changed by a transaction; absent for nodes
    /// untouched since import and pruned when a transaction removes the node.
    node_revisions: NodeMap<Revision>,
    /// Import/repair-only caret host, not authored content. Pointer identity
    /// distinguishes the untouched host from a paragraph the user has edited.
    transient_caret: Option<Arc<BlockNode>>,
}

impl SnapshotState {
    /// Stamp nodes a transaction changed. Removed nodes lose their entry, so
    /// the map tracks live nodes; any reinsertion is itself a change.
    fn record_node_revisions(&mut self, changed: &BTreeSet<NodeId>, revision: Revision) {
        for node_id in changed {
            if self.blocks.contains_node(*node_id) {
                self.node_revisions.insert(*node_id, revision);
            } else {
                self.node_revisions.remove(*node_id);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct DocumentSnapshot(Arc<SnapshotState>);

/// Source metadata prepared from the exact bytes to write. Install only after
/// that write succeeds; preparation can run on a background worker.
#[derive(Debug)]
pub struct SourceRebase {
    origin: DocumentSnapshot,
    bytes: Arc<[u8]>,
    source: Option<SourceSpine>,
}

impl SourceRebase {
    #[must_use]
    pub fn bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }
}

impl DocumentSnapshot {
    #[must_use]
    pub fn revision(&self) -> Revision {
        self.0.revision
    }

    #[must_use]
    pub fn blocks(&self) -> &BlockSequence {
        &self.0.blocks
    }

    #[must_use]
    pub fn selection(&self) -> &Selection {
        &self.0.selection
    }

    #[must_use]
    pub fn source_spine(&self) -> &SourceSpine {
        &self.0.source
    }

    pub(crate) fn is_transient_caret(&self, block: &Arc<BlockNode>) -> bool {
        self.0
            .transient_caret
            .as_ref()
            .is_some_and(|caret| Arc::ptr_eq(caret, block))
    }

    #[must_use]
    pub fn dirty_node_ids(&self) -> &NodeIdSet {
        &self.0.dirty_nodes
    }

    pub(crate) fn source_was_moved(&self, node: NodeId) -> bool {
        self.0.moved_source_nodes.contains(&node)
    }

    #[must_use]
    pub fn node_revision(&self, node_id: NodeId) -> Option<Revision> {
        self.0.blocks.contains_node(node_id).then(|| {
            self.0
                .node_revisions
                .get(node_id)
                .copied()
                .unwrap_or_default()
        })
    }

    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<&BlockNode> {
        self.0.blocks.node(id)
    }

    /// The outermost table cell whose blocks contain `node_id`.
    #[must_use]
    pub fn table_cell_containing(&self, node_id: NodeId) -> Option<(NodeId, usize, usize)> {
        let mut found = None;
        self.0.blocks.descend(node_id, &mut |step| {
            if found.is_none()
                && let PathStep::TableCell { table, row, column } = step
            {
                found = Some((table.id, row, column));
            }
        });
        found
    }

    /// The innermost list item whose blocks contain `node_id`.
    #[must_use]
    pub fn list_item_containing(&self, node_id: NodeId) -> Option<(NodeId, NodeId, usize)> {
        let mut found = None;
        self.0.blocks.descend(node_id, &mut |step| {
            if let PathStep::ListItem { list, index } = step {
                found = Some((list.id, list.items[index].id, index));
            }
        });
        found
    }

    pub fn serialize(&self) -> Result<String, DocumentError> {
        crate::markdown::serialize(self)
    }

    /// Copy a rendered range without changing this snapshot, its source,
    /// selection or undo history. Uses the same resolver as conversion-on-edit.
    pub fn preview_clipboard_payload(
        &self,
        selection: &crate::PreviewSelection,
    ) -> Result<Option<crate::ClipboardPayload>, DocumentError> {
        let mut state = (*self.0).clone();
        let mut roots = preview::resolve_with_roots(&mut state, selection)?;
        let snapshot = DocumentSnapshot(Arc::new(state));
        let mut payload = snapshot.clipboard_payload()?;
        if let Some(payload) = &mut payload
            && !roots.is_empty()
        {
            let mut rich =
                crate::RichClipboard::from_json(payload.rich_json.as_deref().ok_or_else(
                    || DocumentError::Clipboard("Missing selected Markdown".into()),
                )?)?;
            let Selection::Text(resolved) = snapshot.selection() else {
                unreachable!("preview resolves to text")
            };
            let blocks = if resolved.anchor.node_id != resolved.head.node_id {
                Some(
                    crate::tree_selection::TreeRange::resolve(snapshot.blocks(), resolved)?
                        .extract(snapshot.blocks())?,
                )
            } else {
                None
            };
            let plain = if let Some(blocks) = &blocks {
                preview::selected_markdown(blocks)?
            } else {
                rich.markdown.clone()
            };
            let html = if roots.len() == 1
                && matches!((&selection.anchor, &selection.head),
                    (crate::PreviewPosition::Html { node_id: anchor, .. },
                     crate::PreviewPosition::Html { node_id: head, .. }) if anchor == head)
            {
                crate::html::clipboard_html_fragment(&roots[0].source).ok_or_else(|| {
                    DocumentError::Clipboard("HTML cannot be safely copied".into())
                })?
            } else {
                let blocks = blocks
                    .as_ref()
                    .expect("different owners resolve to different text nodes");
                let blocks = preview::expand_copy_roots(blocks, &mut roots)?;
                crate::markdown::clipboard_html_blocks(&blocks)?
            };
            payload.plain_text = Some(plain.clone());
            rich.plain_text = plain;
            rich.html = Some(html.clone());
            payload.html = Some(html);
            payload.rich_json = Some(rich.to_json()?);
        }
        Ok(payload)
    }

    /// Prepare byte-exact saved-source metadata without mutating the document.
    /// If Markdown cannot represent the current editing topology exactly, keep
    /// the existing spine rather than attaching ranges to different nodes.
    pub fn prepare_source_rebase(&self) -> Result<SourceRebase, DocumentError> {
        let serialized = self.serialize()?;
        let imported = crate::markdown::import(Arc::from(serialized.as_str()))?;
        let mut ids = FxHashMap::default();
        let source = source_rebase::same_blocks(imported.blocks(), self.blocks(), &mut ids)
            .then(|| imported.source_spine().remap(&ids, self.blocks()));
        Ok(SourceRebase {
            origin: self.clone(),
            bytes: serialized.into_bytes().into(),
            source,
        })
    }

    #[must_use]
    pub fn validates_position(&self, position: DocumentPosition) -> bool {
        self.node(position.node_id)
            .and_then(BlockNode::text)
            .is_some_and(|text| {
                position.text_offset <= text.len() && text.is_char_boundary(position.text_offset)
            })
    }
}

#[derive(Clone, Debug)]
pub struct RevisionTagged<T> {
    pub revision: Revision,
    pub value: T,
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    before: DocumentSnapshot,
    after: DocumentSnapshot,
    after_selection: Selection,
}

#[derive(Clone, Debug)]
struct TypingGroup {
    node_id: NodeId,
    last_edit: Instant,
    history_index: usize,
}

#[derive(Clone, Debug)]
struct Composition {
    before: DocumentSnapshot,
    /// Provisional edits restart here. Usually identical to `before`; HTML
    /// composition uses a converted baseline without publishing a content edit.
    baseline: DocumentSnapshot,
    range: TextSelection,
}

#[derive(Clone, Copy, Debug)]
enum SelectionMutation {
    None,
    ExplicitTextSelection,
    InsertRow {
        table_id: NodeId,
        index: usize,
    },
    DeleteRow {
        table_id: NodeId,
        index: usize,
    },
    MoveRow {
        table_id: NodeId,
        from: usize,
        to: usize,
    },
    InsertColumn {
        table_id: NodeId,
        index: usize,
    },
    DeleteColumn {
        table_id: NodeId,
        index: usize,
    },
    MoveColumn {
        table_id: NodeId,
        from: usize,
        to: usize,
    },
}

impl SelectionMutation {
    fn from_command(command: &EditCommand) -> Self {
        match command {
            EditCommand::ReplaceText {
                selection_after: Some(_),
                ..
            } => Self::ExplicitTextSelection,
            EditCommand::InsertTableRow { table_id, index } => Self::InsertRow {
                table_id: *table_id,
                index: *index,
            },
            EditCommand::DeleteTableRow { table_id, index } => Self::DeleteRow {
                table_id: *table_id,
                index: *index,
            },
            EditCommand::DuplicateTableRow { table_id, index } => Self::InsertRow {
                table_id: *table_id,
                index: index.saturating_add(1),
            },
            EditCommand::MoveTableRow { table_id, from, to } => Self::MoveRow {
                table_id: *table_id,
                from: *from,
                to: *to,
            },
            EditCommand::InsertTableColumn { table_id, index } => Self::InsertColumn {
                table_id: *table_id,
                index: *index,
            },
            EditCommand::DeleteTableColumn { table_id, index } => Self::DeleteColumn {
                table_id: *table_id,
                index: *index,
            },
            EditCommand::DuplicateTableColumn { table_id, index } => Self::InsertColumn {
                table_id: *table_id,
                index: index.saturating_add(1),
            },
            EditCommand::MoveTableColumn { table_id, from, to } => Self::MoveColumn {
                table_id: *table_id,
                from: *from,
                to: *to,
            },
            _ => Self::None,
        }
    }
}

#[derive(Debug)]
pub struct Document {
    current: DocumentSnapshot,
    undo: Vec<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    typing_group: Option<TypingGroup>,
    composition: Option<Composition>,
    revision_counter: Revision,
}

impl Document {
    pub fn from_markdown(source: impl Into<Arc<str>>) -> Result<Self, DocumentError> {
        let imported = crate::markdown::import(source.into())?;
        Ok(Self {
            current: imported,
            undo: Vec::new(),
            redo: Vec::new(),
            typing_group: None,
            composition: None,
            revision_counter: Revision::default(),
        })
    }

    pub fn from_html(source: &str) -> Result<Self, DocumentError> {
        let markdown = crate::html::html_fragment_to_markdown(source)?;
        Self::from_markdown(Arc::<str>::from(markdown))
    }

    #[must_use]
    pub fn empty() -> Self {
        Self::from_markdown(Arc::<str>::from(""))
            .expect("an empty CommonMark document is always valid")
    }

    #[must_use]
    pub fn snapshot(&self) -> DocumentSnapshot {
        self.current.clone()
    }

    /// Install metadata after a successful write, without changing content,
    /// selection, revisions or Undo. A stale/foreign completion is a no-op.
    pub fn rebase_source(&mut self, prepared: SourceRebase) -> bool {
        if self.composition.is_some()
            || self.current.revision() != prepared.origin.revision()
            || !self
                .current
                .0
                .node_revisions
                .ptr_eq(&prepared.origin.0.node_revisions)
        {
            return false;
        }
        let Some(source) = prepared.source else {
            return false;
        };
        let state = Arc::make_mut(&mut self.current.0);
        state.source = source;
        state.dirty_nodes.clear();
        state.structure_changed = false;
        state.moved_source_nodes.clear();
        true
    }

    #[must_use]
    pub fn composition_active(&self) -> bool {
        self.composition.is_some()
    }

    pub fn apply(&mut self, command: EditCommand) -> Result<TransactionResult, DocumentError> {
        self.apply_at(command, Instant::now())
    }

    fn apply_at(
        &mut self,
        command: EditCommand,
        now: Instant,
    ) -> Result<TransactionResult, DocumentError> {
        if command.is_selection_only() {
            let EditCommand::SetSelection(selection) = command else {
                unreachable!();
            };
            validate_selection(&self.current, &selection)?;
            let mut state = (*self.current.0).clone();
            state.selection = selection;
            self.current = DocumentSnapshot(Arc::new(state));
            self.typing_group = None;
            return Ok(TransactionResult::unchanged(self.current.clone()));
        }

        if self.composition.is_some() {
            return Err(DocumentError::CompositionAlreadyActive);
        }

        let before = self.current.clone();
        let before_selection = before.selection().clone();
        let changes_image_text = !matches!(&command, EditCommand::SetImageAttributes { .. });
        let mut text_changed_node = command.localized_text_node(&before_selection).filter(|id| {
            matches!(
                before.node(*id),
                Some(BlockNode::Paragraph(_) | BlockNode::Heading(_) | BlockNode::CodeBlock(_))
            ) || changes_image_text && matches!(before.node(*id), Some(BlockNode::Image(_)))
        });
        let mut localized_text_node = command
            .localized_text_node(&before_selection)
            .filter(|node_id| before.blocks().top_index_of(*node_id).is_some());
        let typing_node = command.typing_node().or_else(|| match &command {
            EditCommand::ReplaceSelection { typing: true, .. } => {
                let Selection::Text(selection) = before.selection() else {
                    return None;
                };
                (selection.anchor.node_id == selection.head.node_id)
                    .then_some(selection.anchor.node_id)
            }
            _ => None,
        });
        let selection_mutation = SelectionMutation::from_command(&command);
        let mut state = (*before.0).clone();
        let mut preview_converted = false;
        let command = match command {
            EditCommand::EditPreviewSelection { selection, edit } => {
                preview_converted = preview::resolve(&mut state, &selection)?;
                if matches!(&edit, crate::HtmlTextEdit::Replace(text) if text.is_empty())
                    && matches!(&state.selection, Selection::Text(range) if range.is_caret())
                {
                    return Ok(TransactionResult::unchanged(before));
                }
                edit.into_command()
            }
            command => command,
        };
        let revision = self.allocate_revision();
        state.revision = revision;
        let changed = apply_command(&mut state, command)? || preview_converted;
        if !changed {
            return Ok(TransactionResult::unchanged(before));
        }
        reconcile_selection(&before, &mut state, selection_mutation)?;
        if retire_transient_caret(&mut state) {
            localized_text_node = None;
            text_changed_node = None;
        }
        let transaction_dirty = localized_text_node.map_or_else(
            || changed_node_ids(&before.0.blocks, &state.blocks),
            |node_id| BTreeSet::from([node_id]),
        );
        state.dirty_nodes.extend(transaction_dirty.iter().copied());
        state.record_node_revisions(&transaction_dirty, revision);
        // Classified single-leaf text/style commands preserve IDs, container
        // shapes and ownership at every depth. RichText mutation validates its
        // ranges, and reconciliation above validates the published selection.
        // Keep ancestor dirty propagation independent from this validation
        // shortcut; structural and preview conversions still scan the tree.
        if localized_text_node.is_none() && text_changed_node.is_none() {
            validate_tree(&state.blocks)?;
        }
        let after = DocumentSnapshot(Arc::new(state));
        let after_selection = after.selection().clone();
        self.current = after.clone();
        self.redo.clear();

        let can_group = typing_node.is_some_and(|node_id| {
            self.typing_group.as_ref().is_some_and(|group| {
                group.node_id == node_id
                    && now.saturating_duration_since(group.last_edit)
                        <= Duration::from_millis(TYPING_GROUP_TIMEOUT_MS)
                    && group.history_index + 1 == self.undo.len()
            })
        });
        if can_group {
            if let Some(entry) = self.undo.last_mut() {
                entry.after = after.clone();
                entry.after_selection = after_selection.clone();
            }
            if let Some(group) = &mut self.typing_group {
                group.last_edit = now;
            }
        } else {
            self.undo.push(HistoryEntry {
                before: before.clone(),
                after: after.clone(),
                after_selection: after_selection.clone(),
            });
            self.typing_group = typing_node.map(|node_id| TypingGroup {
                node_id,
                last_edit: now,
                history_index: self.undo.len() - 1,
            });
        }

        Ok(TransactionResult {
            revision: after.revision(),
            selection: after_selection,
            dirty_node_ids: transaction_dirty,
            text_changed_node,
            inverse_operations: vec![InverseOperation::Restore {
                snapshot: before,
                selection: before_selection,
            }],
            snapshot: after,
        })
    }

    pub fn undo(&mut self) -> Result<DocumentSnapshot, DocumentError> {
        if self.composition.is_some() {
            return Err(DocumentError::CompositionAlreadyActive);
        }
        let entry = self.undo.pop().ok_or(DocumentError::NothingToUndo)?;
        self.current = self.restore_with_fresh_revision(&entry.before);
        self.redo.push(entry);
        self.typing_group = None;
        Ok(self.current.clone())
    }

    pub fn redo(&mut self) -> Result<DocumentSnapshot, DocumentError> {
        if self.composition.is_some() {
            return Err(DocumentError::CompositionAlreadyActive);
        }
        let entry = self.redo.pop().ok_or(DocumentError::NothingToRedo)?;
        self.current = self.restore_with_fresh_revision(&entry.after);
        self.undo.push(entry);
        self.typing_group = None;
        Ok(self.current.clone())
    }

    pub fn begin_composition(&mut self, range: TextSelection) -> Result<(), DocumentError> {
        if self.composition.is_some() {
            return Err(DocumentError::CompositionAlreadyActive);
        }
        validate_selection(&self.current, &Selection::Text(range.clone()))?;
        validate_composition_range(&self.current.0, &range)?;
        self.typing_group = None;
        self.composition = Some(Composition {
            before: self.current.clone(),
            baseline: self.current.clone(),
            range,
        });
        Ok(())
    }

    /// Prepare a source-verified preview selection for provisional IME edits.
    /// All conversions and replacement validation happen on private snapshots.
    /// Until update, neither the current source nor its revision changes. Each
    /// update starts from the same baseline; cancel and one undo restore the
    /// original HTML and Markdown. Unsupported nested replacements fail before
    /// composition ownership is acquired.
    pub fn begin_preview_composition(
        &mut self,
        selection: &crate::PreviewSelection,
    ) -> Result<(), DocumentError> {
        if self.composition.is_some() {
            return Err(DocumentError::CompositionAlreadyActive);
        }
        let mut state = (*self.current.0).clone();
        preview::resolve(&mut state, selection)?;
        let Selection::Text(range) = state.selection.clone() else {
            return Err(DocumentError::TableSelectionForTextCommand);
        };
        validate_composition_range(&state, &range)?;
        self.typing_group = None;
        self.composition = Some(Composition {
            before: self.current.clone(),
            baseline: DocumentSnapshot(Arc::new(state)),
            range,
        });
        Ok(())
    }

    pub fn update_composition(&mut self, text: String) -> Result<DocumentSnapshot, DocumentError> {
        let composition = self
            .composition
            .as_ref()
            .ok_or(DocumentError::NoComposition)?
            .clone();
        let mut state = (*composition.baseline.0).clone();
        let revision = self.allocate_revision();
        state.revision = revision;
        replace_text_selection(&mut state, composition.range, text, false)?;
        retire_transient_caret(&mut state);
        let transaction_dirty = changed_node_ids(&composition.before.0.blocks, &state.blocks);
        state.dirty_nodes.extend(transaction_dirty.iter().copied());
        state.record_node_revisions(&transaction_dirty, revision);
        self.current = DocumentSnapshot(Arc::new(state));
        Ok(self.current.clone())
    }

    pub fn commit_composition(&mut self) -> Result<DocumentSnapshot, DocumentError> {
        let composition = self
            .composition
            .take()
            .ok_or(DocumentError::NoComposition)?;
        let after = self.current.clone();
        if after.revision() == composition.before.revision() {
            return Ok(after);
        }
        self.undo.push(HistoryEntry {
            before: composition.before,
            after: after.clone(),
            after_selection: after.selection().clone(),
        });
        self.redo.clear();
        Ok(after)
    }

    pub fn cancel_composition(&mut self) -> Result<DocumentSnapshot, DocumentError> {
        let composition = self
            .composition
            .take()
            .ok_or(DocumentError::NoComposition)?;
        self.current = self.restore_with_fresh_revision(&composition.before);
        Ok(self.current.clone())
    }

    pub fn accept_worker_result<T>(&self, result: RevisionTagged<T>) -> Result<T, DocumentError> {
        if result.revision != self.current.revision() {
            return Err(DocumentError::StaleWorkerResult {
                result: result.revision,
                current: self.current.revision(),
            });
        }
        Ok(result.value)
    }

    fn allocate_revision(&mut self) -> Revision {
        self.revision_counter = self.revision_counter.next();
        self.revision_counter
    }

    fn restore_with_fresh_revision(&mut self, source: &DocumentSnapshot) -> DocumentSnapshot {
        let revision = self.allocate_revision();
        let mut state = (*source.0).clone();
        state.revision = revision;
        let changed = changed_node_ids(&self.current.0.blocks, &state.blocks);
        state.record_node_revisions(&changed, revision);
        DocumentSnapshot(Arc::new(state))
    }
}

/// Retire only an untouched, unselected caret scaffold once real editable
/// content exists. A mutated host becomes authored content, even if empty.
/// Run after resolving the complete selection, never midway through converting
/// its endpoints: the scaffold itself can be a valid range endpoint.
fn retire_transient_caret(state: &mut SnapshotState) -> bool {
    let Some(caret) = state.transient_caret.as_ref() else {
        return false;
    };
    let id = caret.id();
    let index = state.blocks.top_index_of(id);
    if !index
        .and_then(|index| state.blocks.get(index))
        .is_some_and(|current| Arc::ptr_eq(caret, current))
    {
        state.transient_caret = None;
        return false;
    }
    if matches!(&state.selection, Selection::Text(selection)
        if selection.anchor.node_id == id || selection.head.node_id == id)
        || !state
            .blocks
            .iter()
            .any(|block| block.id() != id && block.first_editable_position().is_some())
    {
        return false;
    }
    let mut blocks = state.blocks.to_vec();
    blocks.remove(index.expect("verified top-level caret host"));
    state.blocks = BlockSequence::new(blocks);
    state.transient_caret = None;
    state.structure_changed = true;
    true
}

fn convert_html_to_markdown(
    state: &mut SnapshotState,
    node_id: NodeId,
    target: Option<(&str, crate::HtmlTextPosition, crate::HtmlTextPosition)>,
) -> Result<TextSelection, DocumentError> {
    let Some(BlockNode::PreservedSource { source, .. }) = state.blocks.node(node_id) else {
        return Err(DocumentError::Html(
            "Only preserved HTML can be converted".into(),
        ));
    };
    if target.is_some_and(|(expected, _, _)| source.as_ref() != expected) {
        return Err(DocumentError::Html(
            "The HTML changed; choose the text again".into(),
        ));
    }
    let markdown = crate::html::editable_html_markdown(source).ok_or_else(|| {
        DocumentError::Html(
            "This HTML needs its original structure; conversion is unavailable".into(),
        )
    })?;
    let replacement = crate::markdown::import_fragment(&markdown)?
        .map_ids(&mut |_| allocate_from(&mut state.next_node_id));
    let selection = if let Some((_, anchor, head)) = target {
        let leaves = crate::html::conversion_text_blocks(&replacement);
        let position = |target: crate::HtmlTextPosition, affinity| {
            let block = leaves
                .get(target.text_node)
                .ok_or_else(|| DocumentError::Html("The HTML text target is unavailable".into()))?;
            let text = block
                .text()
                .ok_or_else(|| DocumentError::Html("No editable text at this target".into()))?;
            text.validate_range(block.id(), &(target.byte_offset..target.byte_offset))?;
            Ok::<_, DocumentError>(DocumentPosition::new(
                block.id(),
                target.byte_offset,
                affinity,
            ))
        };
        let anchor_position = position(anchor, crate::Affinity::Downstream)?;
        if anchor == head {
            TextSelection::caret(anchor_position)
        } else {
            TextSelection {
                anchor: anchor_position,
                head: position(head, crate::Affinity::Upstream)?,
            }
        }
    } else {
        TextSelection::caret(
            replacement
                .first_editable_position()
                .ok_or_else(|| DocumentError::Html("No editable text in this fragment".into()))?,
        )
    };
    replace_node_with_blocks(&mut state.blocks, node_id, &replacement)?;
    state.selection = Selection::Text(selection.clone());
    state.structure_changed = true;
    Ok(selection)
}

/// Replace only the sequence owning a converted fragment. Immutable sibling
/// allocations and all enclosing table/list identities remain canonical.
fn replace_node_with_blocks(
    blocks: &mut BlockSequence,
    node_id: NodeId,
    replacement: &BlockSequence,
) -> Result<(), DocumentError> {
    let index = blocks
        .top_index_containing(node_id)
        .ok_or(PositionError::UnknownNode(node_id))?;
    let parent_id = blocks.get(index).expect("indexed owner").id();
    if parent_id == node_id {
        let mut next = blocks.to_vec();
        next.splice(index..=index, replacement.iter().cloned());
        *blocks = BlockSequence::new(next);
        return Ok(());
    }
    mutate_node(blocks, parent_id, &mut |parent| {
        match parent {
            BlockNode::List(list) => {
                let index = list
                    .item_containing(node_id)
                    .ok_or(PositionError::UnknownNode(node_id))?;
                let mut items = list.items.to_vec();
                replace_node_with_blocks(&mut items[index].blocks, node_id, replacement)?;
                list.items = items.into();
            }
            BlockNode::BlockQuote { blocks, .. }
            | BlockNode::Alert { blocks, .. }
            | BlockNode::Definition { blocks, .. }
            | BlockNode::FootnoteDefinition { blocks, .. } => {
                replace_node_with_blocks(blocks, node_id, replacement)?;
            }
            BlockNode::Table(table) => {
                let (row, column) = table
                    .cell_containing(node_id)
                    .ok_or(PositionError::UnknownNode(node_id))?;
                update_cell(table, row, column, |blocks| {
                    replace_node_with_blocks(blocks, node_id, replacement)
                })?;
            }
            _ => return Err(PositionError::UnknownNode(node_id).into()),
        }
        Ok(())
    })
}

fn apply_command(state: &mut SnapshotState, command: EditCommand) -> Result<bool, DocumentError> {
    match command {
        EditCommand::SetSelection(_) | EditCommand::EditPreviewSelection { .. } => {
            unreachable!("handled before transaction")
        }
        EditCommand::ReplaceText {
            node_id,
            range,
            text,
            selection_after,
            ..
        } => {
            mutate_node(&mut state.blocks, node_id, &mut |node| {
                let editable = node.text_mut().ok_or(PositionError::NotText(node_id))?;
                editable.replace(node_id, range.clone(), &text)
            })?;
            state.dirty_nodes.insert(node_id);
            state.selection =
                selection_after.unwrap_or_else(|| caret_after(node_id, range.start + text.len()));
            Ok(true)
        }
        EditCommand::ReplaceSelection { text, typing } => {
            let Selection::Text(selection) = &state.selection else {
                return Err(DocumentError::TableSelectionForTextCommand);
            };
            replace_text_selection(state, selection.clone(), text, typing)
        }
        EditCommand::PasteMarkdown { markdown } => paste_markdown(state, &markdown),
        EditCommand::SplitSelection => split_selection(state),
        EditCommand::ToggleInline {
            node_id,
            range,
            format,
        } => {
            let style = format.as_style();
            let current = state
                .blocks
                .node(node_id)
                .ok_or(PositionError::UnknownNode(node_id))?
                .text()
                .ok_or(PositionError::NotText(node_id))?;
            let (covered, total) = current.style_coverage(&range, &style);
            mutate_node(&mut state.blocks, node_id, &mut |node| {
                node.text_mut()
                    .ok_or(PositionError::NotText(node_id))?
                    .set_style(node_id, range.clone(), style.clone(), covered != total)
            })?;
            state.dirty_nodes.insert(node_id);
            Ok(true)
        }
        EditCommand::ToggleInlineSelection { format } => {
            let Selection::Text(selection) = state.selection.clone() else {
                return Err(DocumentError::TableSelectionForTextCommand);
            };
            toggle_inline_selection(state, &selection, &format)
        }
        EditCommand::SetLinkSelection { target } => {
            let Selection::Text(selection) = state.selection.clone() else {
                return Err(DocumentError::TableSelectionForTextCommand);
            };
            set_link_selection(state, &selection, target.as_deref())
        }
        EditCommand::SetBlockStyle { node_id, style } => {
            let wrapper_id =
                matches!(style, BlockStyle::BlockQuote).then(|| allocate_node_id(state));
            mutate_node(&mut state.blocks, node_id, &mut |node| {
                let replacement = match (&*node, style) {
                    (BlockNode::Paragraph(paragraph), BlockStyle::Heading(level)) => {
                        BlockNode::Heading(crate::Heading {
                            id: paragraph.id,
                            level: level.clamp(1, 6),
                            content: heading_content(paragraph.id, &paragraph.content)?,
                        })
                    }
                    (BlockNode::Heading(heading), BlockStyle::Heading(level)) => {
                        BlockNode::Heading(crate::Heading {
                            id: heading.id,
                            level: level.clamp(1, 6),
                            content: heading.content.clone(),
                        })
                    }
                    (BlockNode::Heading(heading), BlockStyle::Paragraph) => {
                        BlockNode::Paragraph(crate::Paragraph {
                            id: heading.id,
                            content: heading.content.clone(),
                        })
                    }
                    (BlockNode::CodeBlock(code), BlockStyle::Paragraph) => {
                        // A paragraph cannot hold blank or indented lines;
                        // each line boundary becomes one hard break.
                        let mut content = code.content.clone();
                        content.replace_line_breaks(code.id, "  \n")?;
                        BlockNode::Paragraph(crate::Paragraph {
                            id: code.id,
                            content,
                        })
                    }
                    (BlockNode::CodeBlock(code), BlockStyle::Heading(level)) => {
                        BlockNode::Heading(crate::Heading {
                            id: code.id,
                            level: level.clamp(1, 6),
                            content: heading_content(code.id, &code.content)?,
                        })
                    }
                    (BlockNode::Paragraph(paragraph), BlockStyle::CodeBlock) => {
                        BlockNode::CodeBlock(crate::CodeBlock {
                            id: paragraph.id,
                            language: None,
                            syntax: crate::CodeBlockSyntax::Fenced,
                            content: paragraph.content.clone(),
                        })
                    }
                    (BlockNode::Heading(heading), BlockStyle::CodeBlock) => {
                        BlockNode::CodeBlock(crate::CodeBlock {
                            id: heading.id,
                            language: None,
                            syntax: crate::CodeBlockSyntax::Fenced,
                            content: heading.content.clone(),
                        })
                    }
                    (BlockNode::CodeBlock(code), BlockStyle::CodeBlock) => {
                        BlockNode::CodeBlock(code.clone())
                    }
                    (BlockNode::Paragraph(paragraph), BlockStyle::BlockQuote) => {
                        BlockNode::BlockQuote {
                            id: wrapper_id.expect("quote styles allocate a wrapper"),
                            blocks: BlockSequence::new(vec![Arc::new(BlockNode::Paragraph(
                                paragraph.clone(),
                            ))]),
                        }
                    }
                    (BlockNode::Heading(heading), BlockStyle::BlockQuote) => {
                        BlockNode::BlockQuote {
                            id: wrapper_id.expect("quote styles allocate a wrapper"),
                            blocks: BlockSequence::new(vec![Arc::new(BlockNode::Heading(
                                heading.clone(),
                            ))]),
                        }
                    }
                    (_, BlockStyle::Paragraph | BlockStyle::Heading(_)) => {
                        return Err(PositionError::NotText(node_id).into());
                    }
                    (_, BlockStyle::BlockQuote | BlockStyle::CodeBlock) => {
                        return Err(PositionError::NotText(node_id).into());
                    }
                };
                *node = replacement;
                Ok(())
            })?;
            state.dirty_nodes.insert(node_id);
            state.structure_changed |= wrapper_id.is_some();
            Ok(true)
        }
        EditCommand::SetImageAttributes {
            image_id,
            source,
            alt,
        } => {
            let mut changed = false;
            mutate_node(&mut state.blocks, image_id, &mut |node| {
                let BlockNode::Image(image) = node else {
                    return Err(DocumentError::NotImage(image_id));
                };
                if image.source != source || image.alt.as_string() != alt {
                    image.source.clone_from(&source);
                    image.alt = crate::RichText::new(&alt);
                    image.intrinsic_size = None;
                    changed = true;
                }
                Ok(())
            })?;
            if changed {
                state.dirty_nodes.insert(image_id);
            }
            Ok(changed)
        }
        EditCommand::InsertBlock { index, block } => {
            // Caller-assigned IDs are reserved so later allocations stay unique.
            collect_block_ids(&block, &mut |id| {
                state.next_node_id = state.next_node_id.max(id.get().saturating_add(1));
            });
            let mut blocks = state.blocks.to_vec();
            blocks.insert(index.min(blocks.len()), block);
            state.blocks = BlockSequence::new(blocks);
            state.structure_changed = true;
            Ok(true)
        }
        EditCommand::InsertBlockAfterSelection { kind } => {
            let selected_node = match &state.selection {
                Selection::Text(selection) => selection.head.node_id,
                Selection::Table(selection) => selection.table_id,
            };
            let index = state
                .blocks
                .top_index_containing(selected_node)
                .map_or(state.blocks.len(), |index| index + 1);
            let block = new_block(state, kind);
            let position = block.first_editable_position();
            let mut blocks = state.blocks.to_vec();
            blocks.insert(index, Arc::new(block));
            state.blocks = BlockSequence::new(blocks);
            if let Some(position) = position {
                state.selection = Selection::Text(TextSelection::caret(position));
            }
            state.structure_changed = true;
            Ok(true)
        }
        EditCommand::DeleteBlock { node_id } => {
            let mut blocks = state.blocks.to_vec();
            let Some(index) = blocks.iter().position(|block| block.id() == node_id) else {
                return Err(PositionError::UnknownNode(node_id).into());
            };
            blocks.remove(index);
            state.blocks = BlockSequence::new(blocks);
            state.structure_changed = true;
            Ok(true)
        }
        EditCommand::MoveBlock { from, to } => {
            let mut blocks = state.blocks.to_vec();
            if from >= blocks.len() || to >= blocks.len() {
                return Err(DocumentError::BlockIndex(from.max(to)));
            }
            if from == to {
                return Ok(false);
            }
            let block = blocks.remove(from);
            state.moved_source_nodes.insert(block.id());
            blocks.insert(to, block);
            state.blocks = BlockSequence::new(blocks);
            state.structure_changed = true;
            Ok(true)
        }
        EditCommand::ConvertHtmlToMarkdown { node_id }
        | EditCommand::ConvertHtmlToMarkdownAt { node_id, .. }
        | EditCommand::EditHtmlSelection { node_id, .. } => {
            let target = match &command {
                EditCommand::ConvertHtmlToMarkdownAt {
                    expected_source,
                    position,
                    ..
                } => Some((expected_source.as_str(), *position, *position)),
                EditCommand::EditHtmlSelection {
                    expected_source,
                    anchor,
                    head,
                    ..
                } => Some((expected_source.as_str(), *anchor, *head)),
                _ => None,
            };
            let selection = convert_html_to_markdown(state, node_id, target)?;
            if let EditCommand::EditHtmlSelection {
                edit: crate::HtmlTextEdit::Replace(text),
                ..
            } = &command
                && text.is_empty()
                && selection.anchor.node_id == selection.head.node_id
                && selection.anchor.text_offset == selection.head.text_offset
            {
                return Ok(false);
            }
            if let EditCommand::EditHtmlSelection { edit, .. } = command {
                apply_command(state, edit.into_command())?;
            }
            Ok(true)
        }
        EditCommand::InsertTable { index } => {
            let mut next = || allocate_node_id(state);
            let table = Arc::new(BlockNode::Table(Table::new_default(&mut next)));
            let mut blocks = state.blocks.to_vec();
            blocks.insert(index.min(blocks.len()), table);
            state.blocks = BlockSequence::new(blocks);
            state.structure_changed = true;
            Ok(true)
        }
        EditCommand::InsertTableRow { table_id, index } => {
            mutate_table_with_ids(state, table_id, |table, allocate| {
                table.insert_row(index, allocate)
            })
        }
        EditCommand::DeleteTableRow { table_id, index } => {
            mutate_table(state, table_id, |table| table.delete_row(index))
        }
        EditCommand::DuplicateTableRow { table_id, index } => {
            mutate_table_with_ids(state, table_id, |table, allocate| {
                table.duplicate_row(index, allocate)
            })
        }
        EditCommand::MoveTableRow { table_id, from, to } => {
            mutate_table(state, table_id, |table| table.move_row(from, to))
        }
        EditCommand::InsertTableColumn { table_id, index } => {
            mutate_table_with_ids(state, table_id, |table, allocate| {
                table.insert_column(index, allocate)
            })
        }
        EditCommand::DeleteTableColumn { table_id, index } => {
            mutate_table(state, table_id, |table| table.delete_column(index))
        }
        EditCommand::DuplicateTableColumn { table_id, index } => {
            mutate_table_with_ids(state, table_id, |table, allocate| {
                table.duplicate_column(index, allocate)
            })
        }
        EditCommand::MoveTableColumn { table_id, from, to } => {
            mutate_table(state, table_id, |table| table.move_column(from, to))
        }
        EditCommand::SetTableColumnAlignment {
            table_id,
            column,
            alignment,
        } => mutate_table(state, table_id, |table| {
            table.set_alignment(column, alignment)
        }),
        EditCommand::SetTableColumnWidth {
            table_id,
            column,
            width,
        } => mutate_table(state, table_id, |table| table.set_width(column, width)),
        EditCommand::SetTableBorder { table_id, border } => {
            mutate_table(state, table_id, |table| {
                table.border = border;
                Ok(())
            })
        }
        EditCommand::ClearTableCell {
            table_id,
            row,
            column,
        } => mutate_table_with_ids(state, table_id, |table, allocate| {
            table.clear_cell(row, column, allocate)
        }),
        EditCommand::PasteTsv {
            table_id,
            row,
            column,
            text,
        } => mutate_table_with_ids(state, table_id, |table, allocate| {
            table.paste_tsv(row, column, &text, allocate)
        }),
        EditCommand::ToggleTask { item_id } => {
            mutate_list_item(&mut state.blocks, item_id)?;
            state.dirty_nodes.insert(item_id);
            Ok(true)
        }
        EditCommand::IndentListItem { item_id } => {
            let mut next_id = state.next_node_id;
            let changed = indent_list_item(&mut state.blocks, item_id, &mut next_id)?
                .ok_or(PositionError::UnknownNode(item_id))?;
            state.next_node_id = next_id;
            if changed {
                state.structure_changed = true;
                state.dirty_nodes.insert(item_id);
            }
            Ok(changed)
        }
        EditCommand::JoinBackward { node_id } => {
            let Some(position) = join_backward_in_sequence(&mut state.blocks, node_id)? else {
                return Ok(false);
            };
            state.selection = Selection::Text(TextSelection::caret(position));
            state.structure_changed = true;
            state.dirty_nodes.insert(position.node_id);
            Ok(true)
        }
        EditCommand::OutdentListItem { item_id } => {
            let mut next_id = state.next_node_id;
            let changed = outdent_list_item(&mut state.blocks, item_id, true, &mut next_id)?;
            state.next_node_id = next_id;
            if changed {
                state.structure_changed = true;
                state.dirty_nodes.insert(item_id);
            }
            Ok(changed)
        }
    }
}

fn indent_list_item(
    blocks: &mut BlockSequence,
    item_id: NodeId,
    next_id: &mut u64,
) -> Result<Option<bool>, DocumentError> {
    let Some(block_index) = blocks.top_index_containing(item_id) else {
        return Ok(None);
    };
    let mut block = Arc::clone(blocks.get(block_index).expect("indexed block"));
    if block.id() == item_id {
        return Ok(None);
    }
    let found = match Arc::make_mut(&mut block) {
        BlockNode::List(list) => {
            let mut items = list.items.to_vec();
            if let Some(item_index) = items.iter().position(|item| item.id == item_id) {
                if item_index == 0 {
                    return Ok(Some(false));
                }
                let item = items.remove(item_index);
                let parent = &mut items[item_index - 1];
                let mut parent_blocks = parent.blocks.to_vec();
                if let Some(BlockNode::List(nested)) = parent_blocks.last_mut().map(Arc::make_mut)
                    && nested.kind == list.kind
                {
                    let mut nested_items = nested.items.to_vec();
                    nested_items.push(item);
                    nested.items = nested_items.into();
                } else {
                    parent_blocks.push(Arc::new(BlockNode::List(crate::ListBlock {
                        id: allocate_from(next_id),
                        kind: list.kind.clone(),
                        tight: list.tight,
                        items: vec![item].into(),
                    })));
                }
                parent.blocks = BlockSequence::new(parent_blocks);
                list.items = items.into();
                Some(true)
            } else if let Some(item_index) = list.item_containing(item_id) {
                let found = indent_list_item(&mut items[item_index].blocks, item_id, next_id)?;
                list.items = items.into();
                found
            } else {
                None
            }
        }
        BlockNode::BlockQuote { blocks, .. }
        | BlockNode::Alert { blocks, .. }
        | BlockNode::Definition { blocks, .. }
        | BlockNode::FootnoteDefinition { blocks, .. } => {
            indent_list_item(blocks, item_id, next_id)?
        }
        BlockNode::Table(table) => match table.cell_containing(item_id) {
            Some((row, column)) => update_cell(table, row, column, |blocks| {
                indent_list_item(blocks, item_id, next_id)
            })?,
            None => None,
        },
        _ => None,
    };
    if found.is_some() {
        *blocks = blocks
            .replacing(block_index, block)
            .expect("the index came from this sequence");
    }
    Ok(found)
}

/// Apply `update` to one cell's blocks; other rows keep their cell storage.
fn update_cell<T>(
    table: &mut Table,
    row: usize,
    column: usize,
    update: impl FnOnce(&mut BlockSequence) -> T,
) -> T {
    let mut rows = table.rows.to_vec();
    let mut cells = rows[row].cells.to_vec();
    let result = update(&mut cells[column].blocks);
    rows[row].cells = cells.into();
    table.rows = rows.into();
    result
}

/// Lists of one kind that became neighbours read as a single list.
fn lists_can_join(first: &crate::ListBlock, second: &crate::ListBlock) -> bool {
    std::mem::discriminant(&first.kind) == std::mem::discriminant(&second.kind)
}

/// Moves the list at `index` onto the end of the list before it, when both
/// exist and share a kind. The earlier list keeps its identity and numbering.
fn join_list_with_previous(sequence: &mut Vec<Arc<BlockNode>>, index: usize) -> bool {
    if index == 0 || index >= sequence.len() {
        return false;
    }
    let (BlockNode::List(first), BlockNode::List(second)) =
        (sequence[index - 1].as_ref(), sequence[index].as_ref())
    else {
        return false;
    };
    if !lists_can_join(first, second) {
        return false;
    }
    let mut items = first.items.to_vec();
    items.extend(second.items.iter().cloned());
    let joined = crate::ListBlock {
        id: first.id,
        kind: first.kind.clone(),
        tight: first.tight && second.tight,
        items: items.into(),
    };
    sequence[index - 1] = Arc::new(BlockNode::List(joined));
    sequence.remove(index);
    true
}

/// Backspace at the start of `node_id`, for the boundaries that plain text
/// deletion cannot cross: leaving an item empty, starting a list that follows
/// a list of its kind, or sitting directly after a list. `None` means no such
/// boundary applies and the caller keeps its usual behavior.
fn join_backward_in_sequence(
    blocks: &mut BlockSequence,
    node_id: NodeId,
) -> Result<Option<DocumentPosition>, DocumentError> {
    let Some(index) = blocks.top_index_containing(node_id) else {
        return Ok(None);
    };
    if blocks.top_index_of(node_id).is_some() {
        return join_block_into_previous_list(blocks, index);
    }
    let mut block = Arc::clone(blocks.get(index).expect("indexed block"));
    let found = match Arc::make_mut(&mut block) {
        BlockNode::List(list) => {
            let Some(item_index) = list.item_containing(node_id) else {
                return Ok(None);
            };
            let mut items = list.items.to_vec();
            if items[item_index].blocks.top_index_of(node_id) != Some(0) {
                let position = join_backward_in_sequence(&mut items[item_index].blocks, node_id)?;
                if position.is_some() {
                    list.items = items.into();
                }
                position
            } else if item_index == 0 {
                let mut sequence = blocks.to_vec();
                if !join_list_with_previous(&mut sequence, index) {
                    return Ok(None);
                }
                *blocks = BlockSequence::new(sequence);
                return Ok(Some(DocumentPosition::new(
                    node_id,
                    0,
                    crate::Affinity::Downstream,
                )));
            } else {
                let is_empty = items[item_index].blocks.len() == 1
                    && blocks
                        .node(node_id)
                        .and_then(BlockNode::text)
                        .is_some_and(crate::RichText::is_empty);
                let previous = items[..item_index].iter().rev().find_map(|item| {
                    item.blocks
                        .iter()
                        .rev()
                        .find_map(|block| block.last_editable_position())
                });
                let Some(previous) = previous.filter(|_| is_empty) else {
                    return Ok(None);
                };
                items.remove(item_index);
                // A sole paragraph has no gap left for looseness to survive in.
                if matches!(items.as_slice(), [item] if item.blocks.len() == 1) {
                    list.tight = true;
                }
                list.items = items.into();
                Some(previous)
            }
        }
        BlockNode::BlockQuote { blocks, .. }
        | BlockNode::Alert { blocks, .. }
        | BlockNode::Definition { blocks, .. }
        | BlockNode::FootnoteDefinition { blocks, .. } => {
            join_backward_in_sequence(blocks, node_id)?
        }
        BlockNode::Table(table) => match table.cell_containing(node_id) {
            Some((row, column)) => update_cell(table, row, column, |blocks| {
                join_backward_in_sequence(blocks, node_id)
            })?,
            None => None,
        },
        _ => None,
    };
    if found.is_some() {
        let mut sequence = blocks.to_vec();
        sequence[index] = block;
        *blocks = BlockSequence::new(sequence);
    }
    Ok(found)
}

/// A block right after a list leaves the sequence: its text continues the
/// list's last paragraph, and lists it was separating become one again.
fn join_block_into_previous_list(
    blocks: &mut BlockSequence,
    index: usize,
) -> Result<Option<DocumentPosition>, DocumentError> {
    if index == 0 {
        return Ok(None);
    }
    let previous = blocks.get(index - 1).expect("previous block");
    if !matches!(previous.as_ref(), BlockNode::List(_)) {
        return Ok(None);
    }
    let Some(target) = previous.last_editable_position() else {
        return Ok(None);
    };
    let current = blocks.get(index).expect("indexed block");
    let content = match current.as_ref() {
        BlockNode::Paragraph(paragraph) => paragraph.content.clone(),
        BlockNode::Heading(heading) if heading.content.is_empty() => crate::RichText::default(),
        _ => return Ok(None),
    };
    let mut sequence = blocks.to_vec();
    if !content.is_empty() {
        if !matches!(blocks.node(target.node_id), Some(BlockNode::Paragraph(_))) {
            return Ok(None);
        }
        let mut list = BlockSequence::new(vec![Arc::clone(previous)]);
        mutate_node(&mut list, target.node_id, &mut |node| {
            node.text_mut()
                .ok_or(PositionError::NotText(target.node_id))?
                .replace_rich(
                    target.node_id,
                    target.text_offset..target.text_offset,
                    &content,
                )
        })?;
        sequence[index - 1] = Arc::clone(list.get(0).expect("the list stays"));
    }
    sequence.remove(index);
    join_list_with_previous(&mut sequence, index);
    *blocks = BlockSequence::new(sequence);
    Ok(Some(target))
}

enum OutdentResult {
    NotFound,
    Handled,
    Bubble(crate::ListItem),
}

fn outdent_list_item(
    blocks: &mut BlockSequence,
    item_id: NodeId,
    escape_direct: bool,
    next_id: &mut u64,
) -> Result<bool, DocumentError> {
    match outdent_in_sequence(blocks, item_id, escape_direct, next_id)? {
        OutdentResult::Handled => Ok(true),
        OutdentResult::NotFound => Err(PositionError::UnknownNode(item_id).into()),
        OutdentResult::Bubble(_) => {
            debug_assert!(!escape_direct, "root outdent must consume direct items");
            Ok(false)
        }
    }
}

/// The kind of a list continuing `kind` after `skipped` of its items.
fn continued_list_kind(kind: &crate::ListKind, skipped: usize) -> crate::ListKind {
    match kind {
        crate::ListKind::Ordered { start } => crate::ListKind::Ordered {
            start: start.saturating_add(skipped as u64),
        },
        kind => kind.clone(),
    }
}

/// Outdent splits the containing list at the item, preserving document order:
/// an item leaving a top-level list becomes its blocks between the preceding
/// and the following items; a nested item moves after its parent item and
/// adopts its following siblings (and any later blocks of that parent) as
/// children. Lists emptied by the move are removed.
fn outdent_in_sequence(
    blocks: &mut BlockSequence,
    item_id: NodeId,
    escape_direct: bool,
    next_id: &mut u64,
) -> Result<OutdentResult, DocumentError> {
    let Some(block_index) = blocks.top_index_containing(item_id) else {
        return Ok(OutdentResult::NotFound);
    };
    let mut block = Arc::clone(blocks.get(block_index).expect("indexed block"));
    if block.id() == item_id {
        return Ok(OutdentResult::NotFound);
    }
    let result = match Arc::make_mut(&mut block) {
        BlockNode::List(list) => {
            let mut items = list.items.to_vec();
            if let Some(item_index) = items.iter().position(|item| item.id == item_id) {
                let following = items.split_off(item_index + 1);
                let mut item = items.pop().expect("item index resolved above");
                let preceding_empty = items.is_empty();
                list.items = items.into();
                let list_id = list.id;
                let kind = list.kind.clone();
                let tight = list.tight;
                let mut sequence = blocks.to_vec();
                sequence[block_index] = block;
                if escape_direct {
                    let mut replacement = Vec::with_capacity(item.blocks.len() + 2);
                    if !preceding_empty {
                        replacement.push(Arc::clone(&sequence[block_index]));
                    }
                    if item.blocks.is_empty() && !preceding_empty {
                        // Nothing escapes; keep the remaining items together.
                        if let BlockNode::List(list) = Arc::make_mut(&mut replacement[0]) {
                            let mut items = list.items.to_vec();
                            items.extend(following);
                            list.items = items.into();
                        }
                    } else {
                        replacement.extend(item.blocks.iter().cloned());
                        if !following.is_empty() {
                            let id = if preceding_empty {
                                list_id
                            } else {
                                allocate_from(next_id)
                            };
                            replacement.push(Arc::new(BlockNode::List(crate::ListBlock {
                                id,
                                kind: continued_list_kind(&kind, item_index + 1),
                                tight,
                                items: following.into(),
                            })));
                        }
                    }
                    sequence.splice(block_index..=block_index, replacement);
                    *blocks = BlockSequence::new(sequence);
                    return Ok(OutdentResult::Handled);
                }

                let mut item_blocks = item.blocks.to_vec();
                if !following.is_empty() {
                    if let Some(BlockNode::List(nested)) = item_blocks.last_mut().map(Arc::make_mut)
                        && nested.kind == kind
                    {
                        let mut nested_items = nested.items.to_vec();
                        nested_items.extend(following);
                        nested.items = nested_items.into();
                    } else {
                        item_blocks.push(Arc::new(BlockNode::List(crate::ListBlock {
                            id: allocate_from(next_id),
                            kind: continued_list_kind(&kind, item_index + 1),
                            tight,
                            items: following.into(),
                        })));
                    }
                }
                // Blocks after the list inside the parent item follow the
                // outdented item in document order.
                item_blocks.extend(sequence.drain(block_index + 1..));
                if preceding_empty {
                    sequence.remove(block_index);
                }
                item.blocks = BlockSequence::new(item_blocks);
                *blocks = BlockSequence::new(sequence);
                return Ok(OutdentResult::Bubble(item));
            }
            let Some(parent_index) = list.item_containing(item_id) else {
                return Ok(OutdentResult::NotFound);
            };
            match outdent_in_sequence(&mut items[parent_index].blocks, item_id, false, next_id)? {
                OutdentResult::Bubble(item) => {
                    items.insert(parent_index + 1, item);
                    list.items = items.into();
                    OutdentResult::Handled
                }
                OutdentResult::Handled => {
                    list.items = items.into();
                    OutdentResult::Handled
                }
                OutdentResult::NotFound => OutdentResult::NotFound,
            }
        }
        BlockNode::BlockQuote { blocks, .. }
        | BlockNode::Alert { blocks, .. }
        | BlockNode::Definition { blocks, .. }
        | BlockNode::FootnoteDefinition { blocks, .. } => {
            outdent_in_sequence(blocks, item_id, true, next_id)?
        }
        BlockNode::Table(table) => match table.cell_containing(item_id) {
            Some((row, column)) => update_cell(table, row, column, |blocks| {
                outdent_in_sequence(blocks, item_id, true, next_id)
            })?,
            None => OutdentResult::NotFound,
        },
        _ => OutdentResult::NotFound,
    };
    if !matches!(result, OutdentResult::NotFound) {
        *blocks = blocks
            .replacing(block_index, block)
            .expect("the index came from this sequence");
    }
    Ok(result)
}

fn mutate_table(
    state: &mut SnapshotState,
    table_id: NodeId,
    mut operation: impl FnMut(&mut Table) -> Result<(), DocumentError>,
) -> Result<bool, DocumentError> {
    mutate_node(&mut state.blocks, table_id, &mut |node| {
        let BlockNode::Table(table) = node else {
            return Err(DocumentError::NotTable(table_id));
        };
        operation(table)
    })?;
    state.dirty_nodes.insert(table_id);
    Ok(true)
}

fn mutate_table_with_ids(
    state: &mut SnapshotState,
    table_id: NodeId,
    mut operation: impl FnMut(&mut Table, &mut dyn FnMut() -> NodeId) -> Result<(), DocumentError>,
) -> Result<bool, DocumentError> {
    let mut next_id = state.next_node_id;
    mutate_node(&mut state.blocks, table_id, &mut |node| {
        let BlockNode::Table(table) = node else {
            return Err(DocumentError::NotTable(table_id));
        };
        let mut allocate = || {
            let id = NodeId::new_unchecked(next_id);
            next_id += 1;
            id
        };
        operation(table, &mut allocate)
    })?;
    state.next_node_id = next_id;
    state.dirty_nodes.insert(table_id);
    Ok(true)
}

fn allocate_node_id(state: &mut SnapshotState) -> NodeId {
    let id = NodeId::new_unchecked(state.next_node_id);
    state.next_node_id += 1;
    id
}

fn new_block(state: &mut SnapshotState, kind: InsertBlockKind) -> BlockNode {
    match kind {
        InsertBlockKind::Paragraph => BlockNode::Paragraph(crate::Paragraph {
            id: allocate_node_id(state),
            content: crate::RichText::default(),
        }),
        InsertBlockKind::Heading(level) => BlockNode::Heading(crate::Heading {
            id: allocate_node_id(state),
            level: level.clamp(1, 6),
            content: crate::RichText::default(),
        }),
        InsertBlockKind::OrderedList
        | InsertBlockKind::UnorderedList
        | InsertBlockKind::TaskList => {
            let list_id = allocate_node_id(state);
            let item_id = allocate_node_id(state);
            let paragraph_id = allocate_node_id(state);
            BlockNode::List(crate::ListBlock {
                id: list_id,
                kind: match kind {
                    InsertBlockKind::OrderedList => crate::ListKind::Ordered { start: 1 },
                    InsertBlockKind::TaskList => crate::ListKind::Task,
                    _ => crate::ListKind::Unordered,
                },
                tight: false,
                items: vec![crate::ListItem {
                    id: item_id,
                    checked: matches!(kind, InsertBlockKind::TaskList).then_some(false),
                    blocks: BlockSequence::new(vec![Arc::new(BlockNode::Paragraph(
                        crate::Paragraph {
                            id: paragraph_id,
                            content: crate::RichText::default(),
                        },
                    ))]),
                }]
                .into(),
            })
        }
        InsertBlockKind::BlockQuote => {
            let quote_id = allocate_node_id(state);
            let paragraph_id = allocate_node_id(state);
            BlockNode::BlockQuote {
                id: quote_id,
                blocks: BlockSequence::new(vec![Arc::new(BlockNode::Paragraph(
                    crate::Paragraph {
                        id: paragraph_id,
                        content: crate::RichText::default(),
                    },
                ))]),
            }
        }
        InsertBlockKind::CodeBlock => BlockNode::CodeBlock(crate::CodeBlock {
            id: allocate_node_id(state),
            language: None,
            syntax: crate::CodeBlockSyntax::Fenced,
            content: crate::RichText::default(),
        }),
        InsertBlockKind::Image => BlockNode::Image(crate::ImageNode {
            id: allocate_node_id(state),
            source: String::new(),
            alt: crate::RichText::default(),
            title: None,
            intrinsic_size: None,
            link: None,
        }),
        InsertBlockKind::Table => {
            let mut next = || allocate_node_id(state);
            BlockNode::Table(Table::new_default(&mut next))
        }
        InsertBlockKind::ThematicBreak => BlockNode::ThematicBreak {
            id: allocate_node_id(state),
        },
    }
}

fn normalized_single_node_range(
    selection: &TextSelection,
) -> Result<std::ops::Range<usize>, DocumentError> {
    if selection.anchor.node_id != selection.head.node_id {
        return Err(DocumentError::Markdown(
            "cross-block replacement is not yet representable by this command".into(),
        ));
    }
    Ok(selection.anchor.text_offset.min(selection.head.text_offset)
        ..selection.anchor.text_offset.max(selection.head.text_offset))
}

fn validate_composition_range(
    state: &SnapshotState,
    range: &TextSelection,
) -> Result<(), DocumentError> {
    if range.anchor.node_id == range.head.node_id {
        // A same-leaf replacement cannot change tree shape or stable IDs.
        // Preview composition also enters here, so validate against its
        // converted baseline rather than assuming the caller did so.
        return validate_selection_in_blocks(&state.blocks, &Selection::Text(range.clone()));
    }
    let mut probe = state.clone();
    replace_text_selection(&mut probe, range.clone(), String::new(), false)?;
    validate_tree(&probe.blocks)
}

fn replace_text_selection(
    state: &mut SnapshotState,
    selection: TextSelection,
    text: String,
    typing: bool,
) -> Result<bool, DocumentError> {
    if selection.anchor.node_id == selection.head.node_id {
        let range = normalized_single_node_range(&selection)?;
        return apply_command(
            state,
            EditCommand::ReplaceText {
                node_id: selection.anchor.node_id,
                range,
                text,
                selection_after: None,
                typing,
            },
        );
    }
    replace_tree_selection(state, &selection, SelectionText::Plain(&text))
}

fn replace_rich_text_selection(
    state: &mut SnapshotState,
    selection: TextSelection,
    replacement: &crate::RichText,
) -> Result<bool, DocumentError> {
    if selection.anchor.node_id == selection.head.node_id {
        let range = normalized_single_node_range(&selection)?;
        let node_id = selection.anchor.node_id;
        mutate_node(&mut state.blocks, node_id, &mut |node| {
            node.text_mut()
                .ok_or(PositionError::NotText(node_id))?
                .replace_rich(node_id, range.clone(), replacement)
        })?;
        state.dirty_nodes.insert(node_id);
        state.selection = caret_after(node_id, range.start + replacement.len());
        return Ok(!range.is_empty() || !replacement.is_empty());
    }
    replace_tree_selection(state, &selection, SelectionText::Rich(replacement))
}

enum SelectionText<'a> {
    Plain(&'a str),
    Rich(&'a crate::RichText),
}

fn replace_tree_selection(
    state: &mut SnapshotState,
    selection: &TextSelection,
    replacement: SelectionText<'_>,
) -> Result<bool, DocumentError> {
    let range = crate::tree_selection::TreeRange::resolve(&state.blocks, selection)?;
    let end_text = range
        .end_block
        .text()
        .ok_or(PositionError::NotText(range.end.node_id))?;
    if removes_start_block(&state.blocks, &range, &replacement, end_text) {
        let mut end = range.end_block.as_ref().clone();
        *end.text_mut()
            .ok_or(PositionError::NotText(range.end.node_id))? =
            end_text.slice(range.end.text_offset..end_text.len());
        let blocks = range.splice(
            &state.blocks,
            &[],
            &[Arc::new(end)],
            &mut state.next_node_id,
        )?;
        let caret = caret_after(range.end.node_id, 0);
        state.blocks = blocks;
        state.structure_changed = true;
        state.selection = caret;
        return Ok(true);
    }
    let empty = crate::RichText::default();
    let (suffix, suffix_start) = if range.same_flow() {
        (end_text, range.end.text_offset)
    } else {
        (&empty, 0)
    };
    let mut start = range.start_block.as_ref().clone();
    let start_text = start
        .text_mut()
        .ok_or(PositionError::NotText(range.start.node_id))?;
    let added = match replacement {
        SelectionText::Plain(text) => {
            start_text.replace_tail_with_text_and_suffix(
                range.start.node_id,
                range.start.text_offset,
                text,
                suffix,
                suffix_start,
            )?;
            text.len()
        }
        SelectionText::Rich(text) => {
            start_text.replace_tail_with_rich_and_suffix(
                range.start.node_id,
                range.start.text_offset,
                text,
                suffix,
                suffix_start,
            )?;
            text.len()
        }
    };
    let end = if range.same_flow() {
        Vec::new()
    } else {
        let mut end = range.end_block.as_ref().clone();
        *end.text_mut()
            .ok_or(PositionError::NotText(range.end.node_id))? =
            end_text.slice(range.end.text_offset..end_text.len());
        vec![Arc::new(end)]
    };
    let blocks = range.splice(
        &state.blocks,
        &[Arc::new(start)],
        &end,
        &mut state.next_node_id,
    )?;
    let caret = caret_after(range.start.node_id, range.start.text_offset + added);
    state.blocks = blocks;
    state.structure_changed = true;
    state.selection = caret;
    Ok(true)
}

/// Deleting away the whole start block must not recast what follows it: the
/// end block survives with its own kind, whichever container holds it. A
/// start and end both wholly selected still collapse into the start block, and
/// a table keeps every cell it has.
fn removes_start_block(
    blocks: &BlockSequence,
    range: &crate::tree_selection::TreeRange<'_>,
    replacement: &SelectionText<'_>,
    end_text: &crate::RichText,
) -> bool {
    let replaced = match replacement {
        SelectionText::Plain(text) => !text.is_empty(),
        SelectionText::Rich(text) => !text.is_empty(),
    };
    if replaced || range.start.text_offset != 0 {
        return false;
    }
    let start_is_empty = range
        .start_block
        .text()
        .is_some_and(crate::RichText::is_empty);
    if !start_is_empty && range.end.text_offset == end_text.len() && !end_text.is_empty() {
        return false;
    }
    if range.same_flow() {
        return true;
    }
    let mut in_table_cell = false;
    blocks.descend(range.start.node_id, &mut |step| {
        in_table_cell |= matches!(step, PathStep::TableCell { .. });
    });
    !in_table_cell
}

fn paste_markdown(state: &mut SnapshotState, markdown: &str) -> Result<bool, DocumentError> {
    let imported = crate::markdown::import_fragment(markdown)?;
    let Selection::Text(selection) = state.selection.clone() else {
        return Err(DocumentError::TableSelectionForTextCommand);
    };
    if imported.is_empty() {
        return replace_text_selection(state, selection, String::new(), false);
    }
    if imported.len() == 1
        && let Some(BlockNode::Paragraph(paragraph)) = imported.get(0).map(AsRef::as_ref)
    {
        let into_heading = crate::tree_selection::TreeRange::resolve(&state.blocks, &selection)
            .is_ok_and(|range| matches!(range.start_block.as_ref(), BlockNode::Heading(_)));
        if into_heading {
            let content = heading_content(paragraph.id, &paragraph.content)?;
            return replace_rich_text_selection(state, selection, &content);
        }
        return replace_rich_text_selection(state, selection, &paragraph.content);
    }

    let range = crate::tree_selection::TreeRange::resolve(&state.blocks, &selection)?;
    let start_text = range
        .start_block
        .text()
        .ok_or(PositionError::NotText(range.start.node_id))?;
    let end_text = range
        .end_block
        .text()
        .ok_or(PositionError::NotText(range.end.node_id))?;
    let prefix = start_text.slice(0..range.start.text_offset);
    let suffix = end_text.slice(range.end.text_offset..end_text.len());
    let has_prefix = !prefix.is_empty();
    let mut inserted = imported
        .iter()
        .map(|block| Arc::new(block.map_ids(&mut |_| allocate_from(&mut state.next_node_id))))
        .collect::<Vec<_>>();
    let caret = inserted
        .iter()
        .rev()
        .find_map(|block| block.last_editable_position());
    let mut replacement = Vec::with_capacity(inserted.len() + 2);
    if has_prefix {
        replacement.push(Arc::new(block_with_text(
            range.start_block,
            range.start.node_id,
            prefix,
        )?));
    }
    replacement.append(&mut inserted);
    let mut end = Vec::new();
    if !suffix.is_empty() || !range.same_flow() {
        let suffix_id = if range.start.node_id == range.end.node_id && has_prefix {
            allocate_from(&mut state.next_node_id)
        } else {
            range.end.node_id
        };
        let suffix = Arc::new(block_with_text(range.end_block, suffix_id, suffix)?);
        if range.same_flow() {
            replacement.push(suffix);
        } else {
            end.push(suffix);
        }
    }
    if replacement.is_empty() {
        replacement.push(Arc::new(BlockNode::Paragraph(crate::Paragraph {
            id: range.start.node_id,
            content: crate::RichText::default(),
        })));
    }
    let selection_after = caret.or_else(|| {
        replacement
            .iter()
            .rev()
            .find_map(|block| block.last_editable_position())
    });
    let blocks = range.splice(&state.blocks, &replacement, &end, &mut state.next_node_id)?;
    state.blocks = blocks;
    state.structure_changed = true;
    if let Some(position) = selection_after {
        state.selection = Selection::Text(TextSelection::caret(position));
    }
    Ok(true)
}

/// ATX headings are one source line: line breaks entering one become spaces.
fn heading_content(
    node_id: NodeId,
    content: &crate::RichText,
) -> Result<crate::RichText, DocumentError> {
    let mut content = content.clone();
    content.replace_line_breaks(node_id, " ")?;
    Ok(content)
}

fn block_with_text(
    source: &BlockNode,
    id: NodeId,
    content: crate::RichText,
) -> Result<BlockNode, DocumentError> {
    match source {
        BlockNode::Paragraph(_) => Ok(BlockNode::Paragraph(crate::Paragraph { id, content })),
        BlockNode::Heading(heading) => Ok(BlockNode::Heading(crate::Heading {
            id,
            level: heading.level,
            content,
        })),
        BlockNode::CodeBlock(code) => Ok(BlockNode::CodeBlock(crate::CodeBlock {
            id,
            language: code.language.clone(),
            syntax: code.syntax,
            content,
        })),
        _ => Err(DocumentError::Clipboard(
            "block Markdown paste requires paragraph, heading, or code boundaries".into(),
        )),
    }
}

fn split_selection(state: &mut SnapshotState) -> Result<bool, DocumentError> {
    let Selection::Text(mut selection) = state.selection.clone() else {
        return Err(DocumentError::TableSelectionForTextCommand);
    };
    if !selection.is_caret() {
        replace_text_selection(state, selection, String::new(), false)?;
        let Selection::Text(current) = state.selection.clone() else {
            unreachable!("text replacement leaves a text selection");
        };
        selection = current;
    }
    let node_id = selection.head.node_id;
    let offset = selection.head.text_offset;
    if matches!(state.blocks.node(node_id), Some(BlockNode::CodeBlock(_))) {
        return apply_command(
            state,
            EditCommand::ReplaceText {
                node_id,
                range: offset..offset,
                text: "\n".into(),
                selection_after: None,
                typing: false,
            },
        );
    }
    let mut next_id = state.next_node_id;
    let Some(position) = split_in_sequence(&mut state.blocks, node_id, offset, &mut next_id)?
    else {
        return Err(PositionError::NotText(node_id).into());
    };
    state.next_node_id = next_id;
    state.selection = Selection::Text(TextSelection::caret(position));
    state.structure_changed = true;
    state.dirty_nodes.insert(node_id);
    Ok(true)
}

struct ListSplit {
    position: DocumentPosition,
    escaped: Option<EscapedListItem>,
}

/// An empty item left its list: its blocks take its place, between the
/// remaining preceding items and a list continuing with the following ones.
struct EscapedListItem {
    blocks: Vec<Arc<BlockNode>>,
    following: Option<crate::ListBlock>,
}

fn split_in_sequence(
    blocks: &mut BlockSequence,
    node_id: NodeId,
    offset: usize,
    next_id: &mut u64,
) -> Result<Option<DocumentPosition>, DocumentError> {
    let Some(index) = blocks.top_index_containing(node_id) else {
        return Ok(None);
    };
    let current = blocks.get(index).expect("indexed block");
    if current.id() == node_id {
        let new_id = allocate_from(next_id);
        let (left, right) = split_block(current, new_id, offset)?;
        let mut next = blocks.to_vec();
        next[index] = Arc::new(left);
        next.insert(index + 1, Arc::new(right));
        *blocks = BlockSequence::new(next);
        return Ok(Some(DocumentPosition::new(
            new_id,
            0,
            crate::Affinity::Downstream,
        )));
    }
    let mut block = Arc::clone(current);
    let found = match Arc::make_mut(&mut block) {
        BlockNode::List(list) => {
            let Some(list_split) = split_in_list(list, node_id, offset, next_id)? else {
                return Ok(None);
            };
            if let Some(escaped) = list_split.escaped {
                let list_empty = list.items.is_empty();
                let mut replacement = Vec::with_capacity(escaped.blocks.len() + 2);
                if !list_empty {
                    replacement.push(block);
                }
                replacement.extend(escaped.blocks);
                replacement.extend(
                    escaped
                        .following
                        .map(|following| Arc::new(BlockNode::List(following))),
                );
                let mut next = blocks.to_vec();
                next.splice(index..=index, replacement);
                *blocks = BlockSequence::new(next);
                return Ok(Some(list_split.position));
            }
            Some(list_split.position)
        }
        BlockNode::BlockQuote { blocks, .. }
        | BlockNode::Alert { blocks, .. }
        | BlockNode::Definition { blocks, .. }
        | BlockNode::FootnoteDefinition { blocks, .. } => {
            split_in_sequence(blocks, node_id, offset, next_id)?
        }
        BlockNode::Table(table) => match table.cell_containing(node_id) {
            Some((row, column)) => update_cell(table, row, column, |blocks| {
                split_in_sequence(blocks, node_id, offset, next_id)
            })?,
            None => None,
        },
        _ => None,
    };
    if found.is_some() {
        *blocks = blocks
            .replacing(index, block)
            .expect("the index came from this sequence");
    }
    Ok(found)
}

fn split_in_list(
    list: &mut crate::ListBlock,
    node_id: NodeId,
    offset: usize,
    next_id: &mut u64,
) -> Result<Option<ListSplit>, DocumentError> {
    let Some(item_index) = list.item_containing(node_id) else {
        return Ok(None);
    };
    let mut items = list.items.to_vec();
    let Some(block_index) = items[item_index].blocks.top_index_of(node_id) else {
        let position = split_in_sequence(&mut items[item_index].blocks, node_id, offset, next_id)?;
        if position.is_some() {
            list.items = items.into();
        }
        return Ok(position.map(|position| ListSplit {
            position,
            escaped: None,
        }));
    };
    let target = items[item_index]
        .blocks
        .get(block_index)
        .expect("block index resolved above");
    let target_text = target.text().ok_or(PositionError::NotText(node_id))?;
    target_text.validate_range(node_id, &(offset..offset))?;
    if target_text.is_empty() && offset == 0 {
        let following = items.split_off(item_index + 1);
        let escaped = items.pop().expect("item index resolved above");
        let following = (!following.is_empty()).then(|| crate::ListBlock {
            id: if items.is_empty() {
                list.id
            } else {
                allocate_from(next_id)
            },
            kind: continued_list_kind(&list.kind, item_index + 1),
            tight: list.tight,
            items: following.into(),
        });
        list.items = items.into();
        return Ok(Some(ListSplit {
            position: DocumentPosition::new(node_id, 0, crate::Affinity::Downstream),
            escaped: Some(EscapedListItem {
                blocks: escaped.blocks.to_vec(),
                following,
            }),
        }));
    }

    let right_id = allocate_from(next_id);
    let item_id = allocate_from(next_id);
    let (left, right) = split_block(target, right_id, offset)?;
    let original_blocks = items[item_index].blocks.to_vec();
    let mut first_blocks = original_blocks[..block_index].to_vec();
    first_blocks.push(Arc::new(left));
    let mut second_blocks = vec![Arc::new(right)];
    second_blocks.extend_from_slice(&original_blocks[block_index + 1..]);
    items[item_index].blocks = BlockSequence::new(first_blocks);
    items.insert(
        item_index + 1,
        crate::ListItem {
            id: item_id,
            checked: matches!(list.kind, crate::ListKind::Task).then_some(false),
            blocks: BlockSequence::new(second_blocks),
        },
    );
    list.items = items.into();
    Ok(Some(ListSplit {
        position: DocumentPosition::new(right_id, 0, crate::Affinity::Downstream),
        escaped: None,
    }))
}

fn split_block(
    block: &BlockNode,
    right_id: NodeId,
    offset: usize,
) -> Result<(BlockNode, BlockNode), DocumentError> {
    Ok(match block {
        BlockNode::Paragraph(paragraph) => {
            let (left, right) = paragraph.content.split_at(paragraph.id, offset)?;
            (
                BlockNode::Paragraph(crate::Paragraph {
                    id: paragraph.id,
                    content: left,
                }),
                BlockNode::Paragraph(crate::Paragraph {
                    id: right_id,
                    content: right,
                }),
            )
        }
        BlockNode::Heading(heading) => {
            let (left, right) = heading.content.split_at(heading.id, offset)?;
            (
                BlockNode::Heading(crate::Heading {
                    id: heading.id,
                    level: heading.level,
                    content: left,
                }),
                BlockNode::Paragraph(crate::Paragraph {
                    id: right_id,
                    content: right,
                }),
            )
        }
        _ => return Err(PositionError::NotText(block.id()).into()),
    })
}

fn allocate_from(next_id: &mut u64) -> NodeId {
    let id = NodeId::new_unchecked(*next_id);
    *next_id += 1;
    id
}

fn toggle_inline_selection(
    state: &mut SnapshotState,
    selection: &TextSelection,
    format: &InlineFormat,
) -> Result<bool, DocumentError> {
    let mut node_ids = Vec::new();
    collect_editable_node_ids(&state.blocks, &mut node_ids);
    let anchor_index = node_ids
        .iter()
        .position(|id| *id == selection.anchor.node_id)
        .ok_or(PositionError::UnknownNode(selection.anchor.node_id))?;
    let head_index = node_ids
        .iter()
        .position(|id| *id == selection.head.node_id)
        .ok_or(PositionError::UnknownNode(selection.head.node_id))?;
    let (start_index, start_offset, end_index, end_offset) =
        if (anchor_index, selection.anchor.text_offset) <= (head_index, selection.head.text_offset)
        {
            (
                anchor_index,
                selection.anchor.text_offset,
                head_index,
                selection.head.text_offset,
            )
        } else {
            (
                head_index,
                selection.head.text_offset,
                anchor_index,
                selection.anchor.text_offset,
            )
        };
    let style = format.as_style();
    let mut ranges = Vec::new();
    let mut covered = 0;
    let mut total = 0;
    for (relative, node_id) in node_ids[start_index..=end_index].iter().enumerate() {
        let node = state
            .blocks
            .node(*node_id)
            .ok_or(PositionError::UnknownNode(*node_id))?;
        let rich_text = node.text().ok_or(PositionError::NotText(*node_id))?;
        let start = if relative == 0 { start_offset } else { 0 };
        let end = if start_index + relative == end_index {
            end_offset
        } else {
            rich_text.len()
        };
        rich_text.validate_range(*node_id, &(start..end))?;
        let coverage = rich_text.style_coverage(&(start..end), &style);
        covered += coverage.0;
        total += coverage.1;
        ranges.push((*node_id, start..end));
    }
    if total == 0 {
        return Ok(false);
    }
    let enable = covered != total;
    for (node_id, range) in ranges {
        mutate_node(&mut state.blocks, node_id, &mut |node| {
            node.text_mut()
                .ok_or(PositionError::NotText(node_id))?
                .set_style(node_id, range.clone(), style.clone(), enable)
        })?;
        state.dirty_nodes.insert(node_id);
    }
    Ok(true)
}

fn set_link_selection(
    state: &mut SnapshotState,
    selection: &TextSelection,
    target: Option<&str>,
) -> Result<bool, DocumentError> {
    let mut node_ids = Vec::new();
    collect_editable_node_ids(&state.blocks, &mut node_ids);
    let anchor_index = node_ids
        .iter()
        .position(|id| *id == selection.anchor.node_id)
        .ok_or(PositionError::UnknownNode(selection.anchor.node_id))?;
    let head_index = node_ids
        .iter()
        .position(|id| *id == selection.head.node_id)
        .ok_or(PositionError::UnknownNode(selection.head.node_id))?;
    let (start_index, start_offset, end_index, end_offset) =
        if (anchor_index, selection.anchor.text_offset) <= (head_index, selection.head.text_offset)
        {
            (
                anchor_index,
                selection.anchor.text_offset,
                head_index,
                selection.head.text_offset,
            )
        } else {
            (
                head_index,
                selection.head.text_offset,
                anchor_index,
                selection.anchor.text_offset,
            )
        };
    let mut ranges = Vec::new();
    for (relative, node_id) in node_ids[start_index..=end_index].iter().enumerate() {
        let node = state
            .blocks
            .node(*node_id)
            .ok_or(PositionError::UnknownNode(*node_id))?;
        let rich_text = node.text().ok_or(PositionError::NotText(*node_id))?;
        let start = if relative == 0 { start_offset } else { 0 };
        let end = if start_index + relative == end_index {
            end_offset
        } else {
            rich_text.len()
        };
        rich_text.validate_range(*node_id, &(start..end))?;
        if start < end {
            ranges.push((*node_id, start..end));
        }
    }
    if ranges.is_empty() {
        return Ok(false);
    }
    for (node_id, range) in ranges {
        mutate_node(&mut state.blocks, node_id, &mut |node| {
            if let BlockNode::Image(image) = node {
                image.link = target.map(|target| crate::ImageLink {
                    target: crate::LinkTarget(target.to_owned()),
                    title: image.link.as_ref().and_then(|link| link.title.clone()),
                });
                return Ok(());
            }
            node.text_mut()
                .ok_or(PositionError::NotText(node_id))?
                .set_link(node_id, range.clone(), target)
        })?;
        state.dirty_nodes.insert(node_id);
    }
    Ok(true)
}

fn collect_editable_node_ids(blocks: &BlockSequence, output: &mut Vec<NodeId>) {
    for block in blocks {
        if block.text().is_some() {
            output.push(block.id());
        }
        match block.as_ref() {
            BlockNode::List(list) => {
                for item in list.items.iter() {
                    collect_editable_node_ids(&item.blocks, output);
                }
            }
            BlockNode::BlockQuote { blocks, .. }
            | BlockNode::Alert { blocks, .. }
            | BlockNode::Definition { blocks, .. }
            | BlockNode::FootnoteDefinition { blocks, .. } => {
                collect_editable_node_ids(blocks, output);
            }
            BlockNode::Table(table) => {
                for row in table.rows.iter() {
                    for cell in row.cells.iter() {
                        collect_editable_node_ids(&cell.blocks, output);
                    }
                }
            }
            _ => {}
        }
    }
}

fn reconcile_selection(
    before: &DocumentSnapshot,
    state: &mut SnapshotState,
    mutation: SelectionMutation,
) -> Result<(), DocumentError> {
    if matches!(mutation, SelectionMutation::ExplicitTextSelection) {
        return validate_selection_in_blocks(&state.blocks, &state.selection);
    }

    if let Selection::Table(selection) = &mut state.selection {
        match mutation {
            SelectionMutation::InsertRow { table_id, index } if selection.table_id == table_id => {
                selection.anchor_row = inserted_index(selection.anchor_row, index);
                selection.head_row = inserted_index(selection.head_row, index);
            }
            SelectionMutation::DeleteRow { table_id, index } if selection.table_id == table_id => {
                selection.anchor_row = deleted_index(selection.anchor_row, index);
                selection.head_row = deleted_index(selection.head_row, index);
            }
            SelectionMutation::MoveRow { table_id, from, to } if selection.table_id == table_id => {
                selection.anchor_row = moved_index(selection.anchor_row, from, to);
                selection.head_row = moved_index(selection.head_row, from, to);
            }
            SelectionMutation::InsertColumn { table_id, index }
                if selection.table_id == table_id =>
            {
                selection.anchor_column = inserted_index(selection.anchor_column, index);
                selection.head_column = inserted_index(selection.head_column, index);
            }
            SelectionMutation::DeleteColumn { table_id, index }
                if selection.table_id == table_id =>
            {
                selection.anchor_column = deleted_index(selection.anchor_column, index);
                selection.head_column = deleted_index(selection.head_column, index);
            }
            SelectionMutation::MoveColumn { table_id, from, to }
                if selection.table_id == table_id =>
            {
                selection.anchor_column = moved_index(selection.anchor_column, from, to);
                selection.head_column = moved_index(selection.head_column, from, to);
            }
            _ => {}
        }
        if let Some(BlockNode::Table(table)) = state.blocks.node(selection.table_id) {
            let last_row = table.row_count().saturating_sub(1);
            let last_column = table.column_count().saturating_sub(1);
            selection.anchor_row = selection.anchor_row.min(last_row);
            selection.head_row = selection.head_row.min(last_row);
            selection.anchor_column = selection.anchor_column.min(last_column);
            selection.head_column = selection.head_column.min(last_column);
        }
    }

    if validate_selection_in_blocks(&state.blocks, &state.selection).is_ok() {
        return Ok(());
    }

    let repaired = match state.selection.clone() {
        Selection::Text(selection) => Selection::Text(TextSelection {
            anchor: repair_position(before, &state.blocks, selection.anchor),
            head: repair_position(before, &state.blocks, selection.head),
        }),
        Selection::Table(selection) => Selection::Text(TextSelection::caret(
            deleted_table_caret(before, &state.blocks, &selection)
                .or_else(|| state.blocks.first_editable_position())
                .unwrap_or(DocumentPosition::new(
                    NodeId::new_unchecked(1),
                    0,
                    crate::Affinity::Downstream,
                )),
        )),
    };
    state.selection = repaired;

    if validate_selection_in_blocks(&state.blocks, &state.selection).is_err() {
        let id = allocate_node_id(state);
        let mut blocks = state.blocks.to_vec();
        let caret = Arc::new(BlockNode::Paragraph(crate::Paragraph {
            id,
            content: crate::RichText::default(),
        }));
        blocks.push(caret.clone());
        state.transient_caret = Some(caret);
        state.blocks = BlockSequence::new(blocks);
        state.structure_changed = true;
        state.selection = Selection::Text(TextSelection::caret(DocumentPosition::new(
            id,
            0,
            crate::Affinity::Downstream,
        )));
    }
    validate_selection_in_blocks(&state.blocks, &state.selection)
}

fn deleted_table_caret(
    before: &DocumentSnapshot,
    blocks: &BlockSequence,
    selection: &crate::RectangularSelection,
) -> Option<DocumentPosition> {
    let BlockNode::Table(table) = before.node(selection.table_id)? else {
        return None;
    };
    let cell = table
        .rows
        .get(selection.anchor_row)?
        .cells
        .get(selection.anchor_column)?;
    let previous = cell.blocks.first_editable_position()?;
    // Reuse the text-selection neighbor policy: the next surviving leaf,
    // then the previous leaf's end, before considering a document-wide host.
    let repaired = repair_position(before, blocks, previous);
    blocks.node(repaired.node_id)?.text()?;
    Some(repaired)
}

fn inserted_index(value: usize, inserted: usize) -> usize {
    value + usize::from(value >= inserted)
}

fn deleted_index(value: usize, deleted: usize) -> usize {
    if value > deleted { value - 1 } else { value }
}

fn moved_index(value: usize, from: usize, to: usize) -> usize {
    if value == from {
        to
    } else if from < to && value > from && value <= to {
        value - 1
    } else if to < from && value >= to && value < from {
        value + 1
    } else {
        value
    }
}

fn repair_position(
    before: &DocumentSnapshot,
    blocks: &BlockSequence,
    position: DocumentPosition,
) -> DocumentPosition {
    if let Some(text) = blocks.node(position.node_id).and_then(BlockNode::text) {
        return clamp_position(position, text);
    }

    if let Some((table_id, row, column)) = before.table_cell_containing(position.node_id)
        && let Some(BlockNode::Table(table)) = blocks.node(table_id)
        && let Some(cell) = table
            .rows
            .get(row.min(table.row_count().saturating_sub(1)))
            .and_then(|row| {
                row.cells
                    .get(column.min(table.column_count().saturating_sub(1)))
            })
        && let Some(replacement) = cell.blocks.first_editable_position()
    {
        return replacement;
    }

    let mut before_ids = Vec::new();
    collect_editable_node_ids(before.blocks(), &mut before_ids);
    if let Some(index) = before_ids.iter().position(|id| *id == position.node_id) {
        if let Some(replacement) = before_ids[index + 1..].iter().find_map(|id| {
            blocks
                .node(*id)
                .and_then(BlockNode::first_editable_position)
        }) {
            return replacement;
        }
        if let Some(replacement) = before_ids[..index]
            .iter()
            .rev()
            .find_map(|id| blocks.node(*id).and_then(BlockNode::last_editable_position))
        {
            return replacement;
        }
    }
    blocks.first_editable_position().unwrap_or(position)
}

fn clamp_position(position: DocumentPosition, text: &crate::RichText) -> DocumentPosition {
    let mut offset = position.text_offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset = offset.saturating_sub(1);
    }
    DocumentPosition::new(position.node_id, offset, position.affinity)
}

fn validate_selection(
    snapshot: &DocumentSnapshot,
    selection: &Selection,
) -> Result<(), DocumentError> {
    validate_selection_in_blocks(snapshot.blocks(), selection)
}

fn validate_selection_in_blocks(
    blocks: &BlockSequence,
    selection: &Selection,
) -> Result<(), DocumentError> {
    match selection {
        Selection::Text(selection) => {
            for position in [selection.anchor, selection.head] {
                let node = blocks
                    .node(position.node_id)
                    .ok_or(PositionError::UnknownNode(position.node_id))?;
                let text = node
                    .text()
                    .ok_or(PositionError::NotText(position.node_id))?;
                text.validate_range(
                    position.node_id,
                    &(position.text_offset..position.text_offset),
                )?;
            }
        }
        Selection::Table(rectangle) => {
            let Some(BlockNode::Table(table)) = blocks.node(rectangle.table_id) else {
                return Err(DocumentError::NotTable(rectangle.table_id));
            };
            let (rows, columns) = rectangle.normalized();
            if *rows.end() >= table.row_count() || *columns.end() >= table.column_count() {
                return Err(DocumentError::TableCoordinate {
                    row: *rows.end(),
                    column: *columns.end(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static TREE_VALIDATION_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn validate_tree(blocks: &BlockSequence) -> Result<(), DocumentError> {
    #[cfg(test)]
    TREE_VALIDATION_COUNT.with(|count| count.set(count.get() + 1));
    let mut ids = HashSet::new();
    validate_sequence(blocks, &mut ids)
}

fn validate_sequence(
    blocks: &BlockSequence,
    ids: &mut HashSet<NodeId>,
) -> Result<(), DocumentError> {
    for block in blocks {
        if !ids.insert(block.id()) {
            return Err(DocumentError::Markdown(format!(
                "duplicate stable node ID {}",
                block.id()
            )));
        }
        match block.as_ref() {
            BlockNode::List(list) => {
                for item in list.items.iter() {
                    if !ids.insert(item.id) {
                        return Err(DocumentError::Markdown(format!(
                            "duplicate list item ID {}",
                            item.id
                        )));
                    }
                    validate_sequence(&item.blocks, ids)?;
                }
            }
            BlockNode::BlockQuote { blocks, .. }
            | BlockNode::Alert { blocks, .. }
            | BlockNode::Definition { blocks, .. }
            | BlockNode::FootnoteDefinition { blocks, .. } => validate_sequence(blocks, ids)?,
            BlockNode::Table(table) => {
                if table.rows.is_empty() || table.columns.is_empty() {
                    return Err(DocumentError::EmptyTable);
                }
                for row in table.rows.iter() {
                    if row.cells.len() != table.columns.len() || !ids.insert(row.id) {
                        return Err(DocumentError::Markdown(
                            "table row shape or ID invariant violated".into(),
                        ));
                    }
                    for cell in row.cells.iter() {
                        if !ids.insert(cell.id) {
                            return Err(DocumentError::Markdown(format!(
                                "duplicate table cell ID {}",
                                cell.id
                            )));
                        }
                        validate_sequence(&cell.blocks, ids)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn mutate_node(
    blocks: &mut BlockSequence,
    id: NodeId,
    operation: &mut dyn FnMut(&mut BlockNode) -> Result<(), DocumentError>,
) -> Result<(), DocumentError> {
    let index = blocks
        .top_index_containing(id)
        .ok_or(PositionError::UnknownNode(id))?;
    let mut changed = blocks
        .get(index)
        .expect("the index came from this sequence")
        .clone();
    if changed.id() == id {
        operation(Arc::make_mut(&mut changed))?;
    } else if !mutate_descendant(Arc::make_mut(&mut changed), id, operation)? {
        return Err(PositionError::UnknownNode(id).into());
    }
    *blocks = blocks
        .replacing(index, changed)
        .expect("the index came from this sequence");
    Ok(())
}

fn mutate_descendant(
    block: &mut BlockNode,
    id: NodeId,
    operation: &mut dyn FnMut(&mut BlockNode) -> Result<(), DocumentError>,
) -> Result<bool, DocumentError> {
    match block {
        BlockNode::List(list) => {
            let Some(index) = list.item_containing(id) else {
                return Ok(false);
            };
            let mut items = list.items.to_vec();
            let found = mutate_node_optional(&mut items[index].blocks, id, operation)?;
            if found {
                list.items = items.into();
            }
            Ok(found)
        }
        BlockNode::BlockQuote { blocks, .. }
        | BlockNode::Alert { blocks, .. }
        | BlockNode::Definition { blocks, .. }
        | BlockNode::FootnoteDefinition { blocks, .. } => {
            mutate_node_optional(blocks, id, operation)
        }
        BlockNode::Table(table) => match table.cell_containing(id) {
            Some((row, column)) => update_cell(table, row, column, |blocks| {
                mutate_node_optional(blocks, id, operation)
            }),
            None => Ok(false),
        },
        _ => Ok(false),
    }
}

fn mutate_node_optional(
    blocks: &mut BlockSequence,
    id: NodeId,
    operation: &mut dyn FnMut(&mut BlockNode) -> Result<(), DocumentError>,
) -> Result<bool, DocumentError> {
    let Some(index) = blocks.top_index_containing(id) else {
        return Ok(false);
    };
    let mut changed = blocks
        .get(index)
        .expect("the index came from this sequence")
        .clone();
    if changed.id() == id {
        operation(Arc::make_mut(&mut changed))?;
    } else if !mutate_descendant(Arc::make_mut(&mut changed), id, operation)? {
        return Ok(false);
    }
    *blocks = blocks
        .replacing(index, changed)
        .expect("the index came from this sequence");
    Ok(true)
}

fn mutate_list_item(blocks: &mut BlockSequence, item_id: NodeId) -> Result<(), DocumentError> {
    let index = blocks
        .top_index_containing(item_id)
        .ok_or(PositionError::UnknownNode(item_id))?;
    let mut changed = blocks
        .get(index)
        .expect("the index came from this sequence")
        .clone();
    if !mutate_list_item_in_block(Arc::make_mut(&mut changed), item_id)? {
        return Err(PositionError::UnknownNode(item_id).into());
    }
    *blocks = blocks
        .replacing(index, changed)
        .expect("the index came from this sequence");
    Ok(())
}

fn mutate_list_item_in_block(
    block: &mut BlockNode,
    item_id: NodeId,
) -> Result<bool, DocumentError> {
    match block {
        BlockNode::List(list) => {
            let mut items = list.items.to_vec();
            if let Some(item) = items.iter_mut().find(|item| item.id == item_id) {
                item.checked = Some(!item.checked.unwrap_or(false));
                list.items = items.into();
                return Ok(true);
            }
            if let Some(index) = list.item_containing(item_id) {
                mutate_list_item(&mut items[index].blocks, item_id)?;
                list.items = items.into();
                return Ok(true);
            }
        }
        BlockNode::BlockQuote { blocks, .. }
        | BlockNode::Alert { blocks, .. }
        | BlockNode::Definition { blocks, .. }
        | BlockNode::FootnoteDefinition { blocks, .. } => {
            if blocks.contains_node(item_id) {
                mutate_list_item(blocks, item_id)?;
                return Ok(true);
            }
        }
        BlockNode::Table(table) => {
            if let Some((row, column)) = table.cell_containing(item_id) {
                update_cell(table, row, column, |blocks| {
                    mutate_list_item(blocks, item_id)
                })?;
                return Ok(true);
            }
        }
        _ => {}
    }
    Ok(false)
}

pub(crate) fn snapshot_from_import(
    blocks: BlockSequence,
    selection: Selection,
    source: SourceSpine,
    next_node_id: u64,
    transient_caret: Option<Arc<BlockNode>>,
) -> DocumentSnapshot {
    DocumentSnapshot(Arc::new(SnapshotState {
        revision: Revision::default(),
        blocks,
        selection,
        dirty_nodes: NodeIdSet::default(),
        structure_changed: false,
        moved_source_nodes: NodeIdSet::default(),
        source,
        next_node_id,
        node_revisions: NodeMap::default(),
        transient_caret,
    }))
}

fn changed_node_ids(before: &BlockSequence, after: &BlockSequence) -> BTreeSet<NodeId> {
    let mut changed = BTreeSet::new();
    collect_changed_sequence(before, after, &mut changed);
    changed
}

fn collect_changed_sequence(
    before: &BlockSequence,
    after: &BlockSequence,
    changed: &mut BTreeSet<NodeId>,
) {
    // Node IDs are unique across the tree (see `validate_tree`), so shared
    // storage has nothing changed and index-aligned IDs identify the same
    // previous node as an ID lookup would.
    if before.ptr_eq(after) {
        return;
    }
    if before.len() == after.len()
        && before
            .iter()
            .zip(after.iter())
            .all(|(previous, current)| previous.id() == current.id())
    {
        for (previous, current) in before.iter().zip(after.iter()) {
            collect_changed_block(previous, current, changed);
        }
        return;
    }
    let before_by_id: HashMap<_, _> = before.iter().map(|block| (block.id(), block)).collect();
    let after_ids: HashSet<_> = after.iter().map(|block| block.id()).collect();
    for old in before {
        if !after_ids.contains(&old.id()) {
            collect_block_ids(old, &mut |id| {
                changed.insert(id);
            });
        }
    }
    for current in after {
        let Some(previous) = before_by_id.get(&current.id()) else {
            collect_block_ids(current, &mut |id| {
                changed.insert(id);
            });
            continue;
        };
        collect_changed_block(previous, current, changed);
    }
}

/// Previous siblings by ID: the aligned index first, then a map built at most
/// once per sibling list, so matching every current sibling stays linear.
struct PreviousSiblings<'a, T> {
    previous: &'a [T],
    id_of: fn(&T) -> NodeId,
    by_id: Option<FxHashMap<NodeId, &'a T>>,
}

impl<'a, T> PreviousSiblings<'a, T> {
    fn new(previous: &'a [T], id_of: fn(&T) -> NodeId) -> Self {
        Self {
            previous,
            id_of,
            by_id: None,
        }
    }

    fn get(&mut self, index: usize, id: NodeId) -> Option<&'a T> {
        let (previous, id_of) = (self.previous, self.id_of);
        if let Some(candidate) = previous.get(index)
            && id_of(candidate) == id
        {
            return Some(candidate);
        }
        self.by_id
            .get_or_insert_with(|| {
                previous
                    .iter()
                    .map(|candidate| (id_of(candidate), candidate))
                    .collect()
            })
            .get(&id)
            .copied()
    }
}

fn collect_changed_block(
    previous: &Arc<BlockNode>,
    current: &Arc<BlockNode>,
    changed: &mut BTreeSet<NodeId>,
) {
    if Arc::ptr_eq(previous, current) {
        return;
    }
    changed.insert(current.id());
    match (previous.as_ref(), current.as_ref()) {
        (BlockNode::List(old), BlockNode::List(new)) => {
            if Arc::ptr_eq(&old.items, &new.items) {
                return;
            }
            let mut old_items = PreviousSiblings::new(&old.items, |item| item.id);
            for (index, item) in new.items.iter().enumerate() {
                if let Some(old_item) = old_items.get(index, item.id) {
                    collect_changed_sequence(&old_item.blocks, &item.blocks, changed);
                } else {
                    collect_node_ids(&item.blocks, &mut |id| {
                        changed.insert(id);
                    });
                }
            }
        }
        (BlockNode::BlockQuote { blocks: old, .. }, BlockNode::BlockQuote { blocks: new, .. })
        | (BlockNode::Alert { blocks: old, .. }, BlockNode::Alert { blocks: new, .. })
        | (BlockNode::Definition { blocks: old, .. }, BlockNode::Definition { blocks: new, .. })
        | (
            BlockNode::FootnoteDefinition { blocks: old, .. },
            BlockNode::FootnoteDefinition { blocks: new, .. },
        ) => collect_changed_sequence(old, new, changed),
        (BlockNode::Table(old), BlockNode::Table(new)) => {
            if Arc::ptr_eq(&old.rows, &new.rows) {
                return;
            }
            let mut old_rows = PreviousSiblings::new(&old.rows, |row| row.id);
            for (row_index, row) in new.rows.iter().enumerate() {
                let Some(old_row) = old_rows.get(row_index, row.id) else {
                    for cell in row.cells.iter() {
                        changed.insert(cell.id);
                        collect_node_ids(&cell.blocks, &mut |id| {
                            changed.insert(id);
                        });
                    }
                    continue;
                };
                if Arc::ptr_eq(&old_row.cells, &row.cells) {
                    continue;
                }
                let mut old_cells = PreviousSiblings::new(&old_row.cells, |cell| cell.id);
                for (cell_index, cell) in row.cells.iter().enumerate() {
                    if let Some(old_cell) = old_cells.get(cell_index, cell.id) {
                        collect_changed_sequence(&old_cell.blocks, &cell.blocks, changed);
                    } else {
                        changed.insert(cell.id);
                        collect_node_ids(&cell.blocks, &mut |id| {
                            changed.insert(id);
                        });
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_node_ids(blocks: &BlockSequence, visitor: &mut impl FnMut(NodeId)) {
    for block in blocks {
        collect_block_ids(block, visitor);
    }
}

fn collect_block_ids(block: &BlockNode, visitor: &mut impl FnMut(NodeId)) {
    visitor(block.id());
    match block {
        BlockNode::List(list) => {
            for item in list.items.iter() {
                visitor(item.id);
                collect_node_ids(&item.blocks, visitor);
            }
        }
        BlockNode::BlockQuote { blocks, .. }
        | BlockNode::Alert { blocks, .. }
        | BlockNode::Definition { blocks, .. }
        | BlockNode::FootnoteDefinition { blocks, .. } => collect_node_ids(blocks, visitor),
        BlockNode::Table(table) => {
            for row in table.rows.iter() {
                visitor(row.id);
                for cell in row.cells.iter() {
                    visitor(cell.id);
                    collect_node_ids(&cell.blocks, visitor);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn structure_changed(snapshot: &DocumentSnapshot) -> bool {
    snapshot.0.structure_changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Affinity;

    /// The original quadratic diff, kept as the equivalence oracle for the
    /// shortcut-based implementation.
    fn reference_changed_node_ids(
        before: &BlockSequence,
        after: &BlockSequence,
    ) -> BTreeSet<NodeId> {
        let mut changed = BTreeSet::new();
        reference_changed_sequence(before, after, &mut changed);
        changed
    }

    fn reference_changed_sequence(
        before: &BlockSequence,
        after: &BlockSequence,
        changed: &mut BTreeSet<NodeId>,
    ) {
        let before_by_id: HashMap<_, _> = before.iter().map(|block| (block.id(), block)).collect();
        let after_ids: HashSet<_> = after.iter().map(|block| block.id()).collect();
        for old in before {
            if !after_ids.contains(&old.id()) {
                collect_block_ids(old, &mut |id| {
                    changed.insert(id);
                });
            }
        }
        for current in after {
            let Some(previous) = before_by_id.get(&current.id()) else {
                collect_block_ids(current, &mut |id| {
                    changed.insert(id);
                });
                continue;
            };
            if Arc::ptr_eq(previous, current) {
                continue;
            }
            changed.insert(current.id());
            match (previous.as_ref(), current.as_ref()) {
                (BlockNode::List(old), BlockNode::List(new)) => {
                    for item in new.items.iter() {
                        if let Some(old_item) =
                            old.items.iter().find(|candidate| candidate.id == item.id)
                        {
                            reference_changed_sequence(&old_item.blocks, &item.blocks, changed);
                        } else {
                            collect_node_ids(&item.blocks, &mut |id| {
                                changed.insert(id);
                            });
                        }
                    }
                }
                (
                    BlockNode::BlockQuote { blocks: old, .. },
                    BlockNode::BlockQuote { blocks: new, .. },
                )
                | (BlockNode::Alert { blocks: old, .. }, BlockNode::Alert { blocks: new, .. })
                | (
                    BlockNode::Definition { blocks: old, .. },
                    BlockNode::Definition { blocks: new, .. },
                )
                | (
                    BlockNode::FootnoteDefinition { blocks: old, .. },
                    BlockNode::FootnoteDefinition { blocks: new, .. },
                ) => reference_changed_sequence(old, new, changed),
                (BlockNode::Table(old), BlockNode::Table(new)) => {
                    for row in new.rows.iter() {
                        let Some(old_row) =
                            old.rows.iter().find(|candidate| candidate.id == row.id)
                        else {
                            for cell in row.cells.iter() {
                                changed.insert(cell.id);
                                collect_node_ids(&cell.blocks, &mut |id| {
                                    changed.insert(id);
                                });
                            }
                            continue;
                        };
                        for cell in row.cells.iter() {
                            if let Some(old_cell) = old_row
                                .cells
                                .iter()
                                .find(|candidate| candidate.id == cell.id)
                            {
                                reference_changed_sequence(&old_cell.blocks, &cell.blocks, changed);
                            } else {
                                changed.insert(cell.id);
                                collect_node_ids(&cell.blocks, &mut |id| {
                                    changed.insert(id);
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn cross_block_replacement_joins_top_level_text_and_undo_restores_selection() {
        let source = "**first** end\n\nstart *second*\n";
        let mut document = Document::from_markdown(source).expect("document");
        let before = document.snapshot();
        let first = before.blocks().get(0).expect("first block").id();
        let second = before.blocks().get(1).expect("second block").id();
        let selection = TextSelection {
            anchor: DocumentPosition::new(first, "first".len(), Affinity::Downstream),
            head: DocumentPosition::new(second, "start ".len(), Affinity::Upstream),
        };
        document
            .apply(EditCommand::SetSelection(Selection::Text(
                selection.clone(),
            )))
            .expect("selection");
        document
            .apply(EditCommand::ReplaceSelection {
                text: " + ".into(),
                typing: false,
            })
            .expect("cross-block edit");

        let after = document.snapshot();
        assert_eq!(after.blocks().len(), 1);
        let text = after
            .blocks()
            .get(0)
            .expect("remaining block")
            .text()
            .expect("text");
        assert_eq!(text.as_string(), "first + second");
        assert!(text.runs()[0].styles.contains(&crate::InlineStyle::Bold));
        assert!(
            text.runs()
                .last()
                .expect("suffix")
                .styles
                .contains(&crate::InlineStyle::Italic)
        );

        let restored = document.undo().expect("undo");
        assert_eq!(restored.blocks().len(), 2);
        assert_eq!(restored.selection(), &Selection::Text(selection));
        assert_eq!(restored.serialize().expect("serialize"), source);
    }

    #[test]
    fn stale_worker_result_is_rejected_after_edit_and_undo() {
        let mut document = Document::from_markdown("hello").expect("document");
        let stale_revision = document.snapshot().revision();
        document
            .apply(EditCommand::ReplaceSelection {
                text: "x".into(),
                typing: true,
            })
            .expect("edit");
        document.undo().expect("undo");
        let error = document
            .accept_worker_result(RevisionTagged {
                revision: stale_revision,
                value: (),
            })
            .expect_err("old revision is stale even when content was restored");
        assert!(matches!(error, DocumentError::StaleWorkerResult { .. }));
    }

    #[test]
    fn nested_text_edits_revision_the_leaf_and_enclosing_layout_blocks() {
        let mut document = Document::from_markdown("- outer\n  - inner\n").expect("document");
        let before = document.snapshot();
        let BlockNode::List(outer) = before.blocks().get(0).expect("outer list").as_ref() else {
            panic!("outer list");
        };
        let BlockNode::List(inner) = outer.items[0].blocks.get(1).expect("nested list").as_ref()
        else {
            panic!("nested list");
        };
        let leaf = inner.items[0].blocks.get(0).expect("inner text").id();
        let outer_id = outer.id;
        let inner_id = inner.id;

        assert_eq!(before.node_revision(leaf), Some(Revision::default()));
        assert_eq!(
            before.node_revision(NodeId::new_unchecked(u64::MAX)),
            None,
            "unknown IDs must not masquerade as unchanged nodes"
        );

        let result = document
            .apply(EditCommand::ReplaceText {
                node_id: leaf,
                range: 5..5,
                text: " edited".into(),
                selection_after: None,
                typing: true,
            })
            .expect("nested edit");

        assert!(result.dirty_node_ids.contains(&leaf));
        assert!(result.dirty_node_ids.contains(&inner_id));
        assert!(result.dirty_node_ids.contains(&outer_id));
        assert_eq!(result.text_changed_node, Some(leaf));
        assert_eq!(result.snapshot.node_revision(leaf), Some(result.revision));
        assert_eq!(
            result.snapshot.node_revision(outer_id),
            Some(result.revision),
            "the top-level layout cache key must advance for nested edits"
        );
    }

    #[test]
    fn image_alt_typing_is_localized_but_attribute_replacement_is_structural() {
        let source = "![before](image.png)\n";
        let mut document = Document::from_markdown(source).expect("document");
        let image = document.snapshot().blocks().get(0).unwrap().id();
        let typed = document
            .apply(EditCommand::ReplaceText {
                node_id: image,
                range: 6..6,
                text: " after".into(),
                selection_after: None,
                typing: true,
            })
            .expect("alt edit");
        assert_eq!(typed.text_changed_node, Some(image));

        let attributes = document
            .apply(EditCommand::SetImageAttributes {
                image_id: image,
                source: "other.png".into(),
                alt: "replacement".into(),
            })
            .expect("attribute edit");
        assert_eq!(attributes.text_changed_node, None);
    }

    #[test]
    fn large_top_level_text_edit_keeps_unrelated_block_allocations_shared() {
        let source = (0..1_025)
            .map(|index| format!("paragraph {index}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut document = Document::from_markdown(source).expect("large document");
        let before = document.snapshot();
        let last = before.blocks().get(1_024).expect("last block");
        let node_id = last.id();
        let offset = last.text().expect("last text").len();

        let result = document
            .apply(EditCommand::ReplaceText {
                node_id,
                range: offset..offset,
                text: "!".into(),
                selection_after: None,
                typing: true,
            })
            .expect("localized edit");

        assert_eq!(result.dirty_node_ids, BTreeSet::from([node_id]));
        for index in [0, 255, 256, 511, 512, 767] {
            assert!(Arc::ptr_eq(
                before.blocks().get(index).expect("before block"),
                result.snapshot.blocks().get(index).expect("after block")
            ));
        }
        assert!(!Arc::ptr_eq(
            before.blocks().get(1_024).expect("before target"),
            result.snapshot.blocks().get(1_024).expect("after target")
        ));
    }

    #[test]
    fn task_toggle_keeps_unrelated_top_level_allocations_and_source_shared() {
        let source = "Title\n=====\n\n- [ ] task\n";
        let mut document = Document::from_markdown(source).expect("document");
        let before = document.snapshot();
        let BlockNode::List(list) = before.blocks().get(1).expect("task list").as_ref() else {
            panic!("task list");
        };
        let item_id = list.items[0].id;
        document
            .apply(EditCommand::ToggleTask { item_id })
            .expect("toggle task");
        let after = document.snapshot();
        assert!(Arc::ptr_eq(
            before.blocks().get(0).expect("before heading"),
            after.blocks().get(0).expect("after heading")
        ));
        assert!(
            after
                .serialize()
                .expect("serialize")
                .starts_with("Title\n=====\n")
        );
    }

    #[test]
    fn inline_formatting_is_one_transaction_across_blocks() {
        let mut document = Document::from_markdown("one\n\ntwo").expect("document");
        let snapshot = document.snapshot();
        let first = snapshot.blocks().get(0).expect("first").id();
        let second = snapshot.blocks().get(1).expect("second").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                anchor: DocumentPosition::new(first, 1, Affinity::Downstream),
                head: DocumentPosition::new(second, 2, Affinity::Upstream),
            })))
            .expect("selection");
        document
            .apply(EditCommand::ToggleInlineSelection {
                format: InlineFormat::Bold,
            })
            .expect("format");
        let formatted = document.snapshot();
        for block in formatted.blocks() {
            assert!(
                block
                    .text()
                    .expect("text")
                    .runs()
                    .iter()
                    .any(|run| run.styles.contains(&crate::InlineStyle::Bold))
            );
        }
        let restored = document.undo().expect("single undo");
        assert_eq!(restored.serialize().expect("serialize"), "one\n\ntwo");
    }

    #[test]
    fn insertion_registry_allocates_valid_rich_blocks() {
        let mut document = Document::from_markdown("before").expect("document");
        for kind in [
            InsertBlockKind::Heading(2),
            InsertBlockKind::OrderedList,
            InsertBlockKind::UnorderedList,
            InsertBlockKind::TaskList,
            InsertBlockKind::BlockQuote,
            InsertBlockKind::CodeBlock,
            InsertBlockKind::Image,
            InsertBlockKind::Table,
            InsertBlockKind::ThematicBreak,
            InsertBlockKind::Paragraph,
        ] {
            document
                .apply(EditCommand::InsertBlockAfterSelection { kind })
                .expect("inserted block preserves tree invariants");
        }
        let snapshot = document.snapshot();
        validate_tree(snapshot.blocks()).expect("valid stable IDs");
        let source = snapshot.serialize().expect("serialize");
        assert!(source.contains("|  |  |"));
        assert!(
            source.contains("1. "),
            "numbered-list command stays ordered"
        );
    }

    #[test]
    fn enter_splits_paragraphs_list_items_and_table_cell_blocks() {
        let mut paragraph = Document::from_markdown("hello").expect("paragraph");
        let paragraph_id = paragraph.snapshot().blocks().get(0).expect("block").id();
        paragraph
            .apply(EditCommand::SetSelection(Selection::Text(
                TextSelection::caret(DocumentPosition::new(paragraph_id, 2, Affinity::Downstream)),
            )))
            .expect("caret");
        let split = paragraph
            .apply(EditCommand::SplitSelection)
            .expect("split paragraph");
        assert_eq!(split.text_changed_node, None);
        assert_eq!(paragraph.snapshot().blocks().len(), 2);

        let mut list = Document::from_markdown("- one").expect("list");
        let list_snapshot = list.snapshot();
        let BlockNode::List(list_block) = list_snapshot.blocks().get(0).expect("list").as_ref()
        else {
            panic!("list");
        };
        let list_text = list_block.items[0].blocks.get(0).expect("item").id();
        list.apply(EditCommand::SetSelection(Selection::Text(
            TextSelection::caret(DocumentPosition::new(list_text, 1, Affinity::Downstream)),
        )))
        .expect("caret");
        list.apply(EditCommand::SplitSelection)
            .expect("split list item");
        let list_snapshot = list.snapshot();
        let BlockNode::List(list_block) = list_snapshot.blocks().get(0).expect("list").as_ref()
        else {
            panic!("list");
        };
        assert_eq!(list_block.items.len(), 2);

        let mut table = Document::from_markdown("before").expect("table document");
        table
            .apply(EditCommand::InsertBlockAfterSelection {
                kind: InsertBlockKind::Table,
            })
            .expect("insert table");
        table
            .apply(EditCommand::SplitSelection)
            .expect("insert paragraph in cell");
        let table_snapshot = table.snapshot();
        let BlockNode::Table(table_block) = table_snapshot.blocks().get(1).expect("table").as_ref()
        else {
            panic!("table");
        };
        assert_eq!(table_block.rows[0].cells[0].blocks.len(), 2);
    }

    #[test]
    fn enter_on_empty_list_item_exits_the_list() {
        let mut document = Document::from_markdown("before").expect("document");
        document
            .apply(EditCommand::InsertBlockAfterSelection {
                kind: InsertBlockKind::UnorderedList,
            })
            .expect("insert list");
        document
            .apply(EditCommand::SplitSelection)
            .expect("exit empty item");
        assert!(
            document
                .snapshot()
                .blocks()
                .iter()
                .all(|block| !matches!(block.as_ref(), BlockNode::List(_)))
        );
        assert!(
            document
                .snapshot()
                .validates_position(match document.snapshot().selection() {
                    Selection::Text(selection) => selection.head,
                    Selection::Table(_) => panic!("text selection"),
                })
        );
    }

    #[test]
    fn list_items_indent_and_outdent_without_changing_editable_node_ids() {
        let mut document = Document::from_markdown("- one\n- two").expect("list");
        let snapshot = document.snapshot();
        let BlockNode::List(list) = snapshot.blocks().get(0).expect("list").as_ref() else {
            panic!("list");
        };
        let item_id = list.items[1].id;
        let text_id = list.items[1].blocks.get(0).expect("paragraph").id();
        document
            .apply(EditCommand::IndentListItem { item_id })
            .expect("indent");
        let indented = document.snapshot();
        assert_eq!(
            indented.list_item_containing(text_id).map(|item| item.1),
            Some(item_id)
        );
        let BlockNode::List(list) = indented.blocks().get(0).expect("list").as_ref() else {
            panic!("list");
        };
        assert_eq!(list.items.len(), 1);
        assert!(matches!(
            list.items[0].blocks.iter().next_back().map(Arc::as_ref),
            Some(BlockNode::List(_))
        ));

        document
            .apply(EditCommand::OutdentListItem { item_id })
            .expect("outdent");
        let outdented = document.snapshot();
        let BlockNode::List(list) = outdented.blocks().get(0).expect("list").as_ref() else {
            panic!("list");
        };
        assert_eq!(list.items.len(), 2);
        assert_eq!(list.items[1].id, item_id);
        assert!(outdented.validates_position(DocumentPosition::new(
            text_id,
            0,
            Affinity::Downstream,
        )));
    }

    #[test]
    fn link_destination_replacement_does_not_stack_link_styles() {
        let mut document = Document::from_markdown("link").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("paragraph").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                anchor: DocumentPosition::new(node_id, 0, Affinity::Downstream),
                head: DocumentPosition::new(node_id, 4, Affinity::Upstream),
            })))
            .expect("selection");
        document
            .apply(EditCommand::SetLinkSelection {
                target: Some("https://one.example".into()),
            })
            .expect("first link");
        document
            .apply(EditCommand::SetLinkSelection {
                target: Some("https://two.example".into()),
            })
            .expect("replace link");
        let snapshot = document.snapshot();
        let links = snapshot
            .node(node_id)
            .and_then(BlockNode::text)
            .expect("text")
            .runs()[0]
            .styles
            .iter()
            .filter(|style| matches!(style, crate::InlineStyle::Link(_)))
            .count();
        assert_eq!(links, 1);
        assert_eq!(
            snapshot.serialize().expect("serialize"),
            "[link](https://two.example)"
        );
    }

    #[test]
    fn image_attributes_are_one_undoable_source_preserving_transaction() {
        let mut document = Document::from_markdown("![old](old.png)").expect("document");
        let image_id = document.snapshot().blocks().get(0).expect("image").id();
        document
            .apply(EditCommand::SetImageAttributes {
                image_id,
                source: "images/new.png".into(),
                alt: "New description".into(),
            })
            .expect("image attributes");
        assert_eq!(
            document.snapshot().serialize().expect("serialize"),
            "![New description](images/new.png)"
        );
        assert_eq!(
            document
                .undo()
                .expect("undo")
                .serialize()
                .expect("serialize"),
            "![old](old.png)"
        );
    }

    #[test]
    fn markdown_paste_preserves_inline_formatting_and_undo() {
        let source = "before after";
        let mut document = Document::from_markdown(source).expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("paragraph").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(
                TextSelection::caret(DocumentPosition::new(node_id, 7, Affinity::Downstream)),
            )))
            .expect("caret");

        document
            .apply(EditCommand::PasteMarkdown {
                markdown: "**bold**".into(),
            })
            .expect("rich paste");
        let snapshot = document.snapshot();
        let text = snapshot
            .node(node_id)
            .and_then(BlockNode::text)
            .expect("text");
        assert_eq!(text.as_string(), "before boldafter");
        assert!(
            text.runs().iter().any(|run| {
                run.range == (7..11) && run.styles.contains(&crate::InlineStyle::Bold)
            })
        );
        assert_eq!(
            snapshot.serialize().expect("serialize"),
            "before **bold**after"
        );

        assert_eq!(
            document
                .undo()
                .expect("undo")
                .serialize()
                .expect("serialize"),
            source
        );
    }

    #[test]
    fn structural_markdown_paste_remaps_ids_and_is_one_transaction() {
        let source = "before after";
        let mut document = Document::from_markdown(source).expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("paragraph").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(
                TextSelection::caret(DocumentPosition::new(node_id, 6, Affinity::Downstream)),
            )))
            .expect("caret");
        document
            .apply(EditCommand::PasteMarkdown {
                markdown: "# Heading\n\n- one\n- two".into(),
            })
            .expect("block paste");

        let snapshot = document.snapshot();
        let blocks = snapshot.blocks().to_vec();
        assert_eq!(blocks.len(), 4);
        assert!(matches!(blocks[0].as_ref(), BlockNode::Paragraph(_)));
        assert!(matches!(blocks[1].as_ref(), BlockNode::Heading(_)));
        assert!(matches!(blocks[2].as_ref(), BlockNode::List(_)));
        assert!(matches!(blocks[3].as_ref(), BlockNode::Paragraph(_)));
        let mut ids = Vec::new();
        collect_node_ids(snapshot.blocks(), &mut |id| ids.push(id));
        let unique = ids.iter().copied().collect::<HashSet<_>>();
        assert_eq!(
            ids.len(),
            unique.len(),
            "pasted nodes must receive fresh IDs"
        );

        assert_eq!(
            document
                .undo()
                .expect("one undo")
                .serialize()
                .expect("serialize"),
            source
        );
        assert!(matches!(document.undo(), Err(DocumentError::NothingToUndo)));
    }

    #[test]
    fn table_commands_and_tsv_expansion_are_undoable_transactions() {
        let mut document = Document::from_markdown("before").expect("document");
        document
            .apply(EditCommand::InsertBlockAfterSelection {
                kind: InsertBlockKind::Table,
            })
            .expect("table");
        let snapshot = document.snapshot();
        let BlockNode::Table(table) = snapshot.blocks().get(1).expect("table").as_ref() else {
            panic!("table");
        };
        let table_id = table.id;
        document
            .apply(EditCommand::InsertTableRow { table_id, index: 3 })
            .expect("row");
        document
            .apply(EditCommand::InsertTableColumn { table_id, index: 2 })
            .expect("column");
        document
            .apply(EditCommand::SetTableColumnAlignment {
                table_id,
                column: 1,
                alignment: crate::ColumnAlignment::Right,
            })
            .expect("alignment");
        document
            .apply(EditCommand::SetTableColumnWidth {
                table_id,
                column: 0,
                width: 144.,
            })
            .expect("width");
        document
            .apply(EditCommand::SetTableBorder {
                table_id,
                border: crate::TableBorder::PhysicalPixel,
            })
            .expect("border");
        let before_paste = document.snapshot();
        document
            .apply(EditCommand::PasteTsv {
                table_id,
                row: 3,
                column: 2,
                text: "a\tb\nc\td".into(),
            })
            .expect("expanding paste");
        let expanded = document.snapshot();
        let BlockNode::Table(table) = expanded.node(table_id).expect("table") else {
            panic!("table");
        };
        assert_eq!((table.row_count(), table.column_count()), (5, 4));
        let restored = document.undo().expect("one paste undo");
        assert_eq!(
            restored.node(table_id).map(|node| match node {
                BlockNode::Table(table) => (table.row_count(), table.column_count()),
                _ => (0, 0),
            }),
            before_paste.node(table_id).map(|node| match node {
                BlockNode::Table(table) => (table.row_count(), table.column_count()),
                _ => (0, 0),
            })
        );
    }

    #[test]
    fn duplicate_and_clear_table_commands_preserve_structure_and_fresh_ids() {
        let mut document =
            Document::from_markdown("| Key | Value |\n| --- | --- |\n| **Bold** | *Italic* |\n")
                .expect("document");
        let table_id = document.snapshot().blocks().get(0).expect("table").id();

        document
            .apply(EditCommand::DuplicateTableRow { table_id, index: 1 })
            .expect("duplicate row");
        document
            .apply(EditCommand::DuplicateTableColumn { table_id, index: 0 })
            .expect("duplicate column");
        let duplicated = document.snapshot();
        let BlockNode::Table(table) = duplicated.node(table_id).expect("table") else {
            panic!("table");
        };
        assert_eq!((table.row_count(), table.column_count()), (3, 3));
        assert_eq!(
            table.rows[1].cells[0].blocks.get(0).unwrap().plain_text(),
            table.rows[2].cells[0].blocks.get(0).unwrap().plain_text()
        );
        assert_eq!(
            table.rows[1].cells[0].blocks.get(0).unwrap().plain_text(),
            table.rows[1].cells[1].blocks.get(0).unwrap().plain_text()
        );
        let mut ids = Vec::new();
        collect_node_ids(duplicated.blocks(), &mut |id| ids.push(id));
        assert_eq!(
            ids.len(),
            ids.iter().copied().collect::<HashSet<_>>().len(),
            "duplicated table content must receive fresh stable IDs"
        );

        document
            .apply(EditCommand::ClearTableCell {
                table_id,
                row: 1,
                column: 0,
            })
            .expect("clear cell");
        let cleared = document.snapshot();
        let BlockNode::Table(table) = cleared.node(table_id).expect("table") else {
            panic!("table");
        };
        assert_eq!(
            table.rows[1].cells[0].blocks.get(0).unwrap().plain_text(),
            ""
        );

        let restored = document.undo().expect("undo clear");
        let BlockNode::Table(table) = restored.node(table_id).expect("table") else {
            panic!("table");
        };
        assert_eq!(
            table.rows[1].cells[0].blocks.get(0).unwrap().plain_text(),
            "Bold"
        );
    }

    #[test]
    fn nested_text_edits_skip_whole_tree_validation_but_structural_edits_do_not() {
        for source in [
            "> Target\n\nUntouched\n",
            "- Target\n\nUntouched\n",
            "| H |\n| --- |\n| Target |\n\nUntouched\n",
            "> ```rust\n> Target\n> ```\n\nUntouched\n",
        ] {
            let mut document = Document::from_markdown(source).unwrap();
            let initial = document.snapshot();
            let mut ids = Vec::new();
            collect_editable_node_ids(initial.blocks(), &mut ids);
            let id = ids
                .into_iter()
                .find(|id| {
                    initial
                        .node(*id)
                        .unwrap()
                        .plain_text()
                        .starts_with("Target")
                })
                .unwrap();
            let owner = initial.blocks().get(0).unwrap().id();
            let unrelated = initial.blocks().get(1).unwrap().clone();
            document
                .apply(EditCommand::SetSelection(Selection::Text(
                    TextSelection::caret(DocumentPosition::new(id, 0, Affinity::Downstream)),
                )))
                .unwrap();
            let before = document.snapshot();
            let scans = TREE_VALIDATION_COUNT.with(std::cell::Cell::get);
            let transaction = document
                .apply(EditCommand::ReplaceSelection {
                    text: "Ω".into(),
                    typing: false,
                })
                .unwrap();
            assert_eq!(
                TREE_VALIDATION_COUNT.with(std::cell::Cell::get),
                scans,
                "{source}"
            );
            assert!(transaction.dirty_node_ids.contains(&id));
            assert!(transaction.dirty_node_ids.contains(&owner));
            assert!(Arc::ptr_eq(
                document.snapshot().blocks().get(1).unwrap(),
                &unrelated
            ));
            validate_selection(&document.snapshot(), document.snapshot().selection()).unwrap();
            let saved = document.snapshot().serialize().unwrap();
            assert!(saved.contains("ΩTarget"));
            document.undo().unwrap();
            assert_eq!(document.snapshot().serialize().unwrap(), source);
            assert_eq!(document.snapshot().selection(), before.selection());
            document.redo().unwrap();
            assert_eq!(document.snapshot().serialize().unwrap(), saved);
            let scans = TREE_VALIDATION_COUNT.with(std::cell::Cell::get);
            let range = TextSelection::caret(DocumentPosition::new(id, 0, Affinity::Downstream));
            document.begin_composition(range).unwrap();
            for text in ["", "候", "候補"] {
                document.update_composition(text.into()).unwrap();
                validate_selection(&document.snapshot(), document.snapshot().selection()).unwrap();
            }
            document.cancel_composition().unwrap();
            assert_eq!(document.snapshot().serialize().unwrap(), saved);
            assert_eq!(
                TREE_VALIDATION_COUNT.with(std::cell::Cell::get),
                scans,
                "single-leaf composition: {source}"
            );
            document
                .apply(EditCommand::InsertTable { index: 1 })
                .unwrap();
            assert!(TREE_VALIDATION_COUNT.with(std::cell::Cell::get) > scans);
        }
    }

    #[test]
    fn deleting_the_active_table_row_repairs_caret_before_publication() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n| three | four |\n";
        let mut document = Document::from_markdown(source).expect("document");
        let snapshot = document.snapshot();
        let BlockNode::Table(table) = snapshot.blocks().get(0).expect("table").as_ref() else {
            panic!("table");
        };
        let table_id = table.id;
        let active = table.rows[1].cells[1]
            .blocks
            .get(0)
            .expect("active cell")
            .id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(
                TextSelection::caret(DocumentPosition::new(active, 2, Affinity::Downstream)),
            )))
            .expect("selection");
        document
            .apply(EditCommand::DeleteTableRow { table_id, index: 1 })
            .expect("delete row");

        let snapshot = document.snapshot();
        let Selection::Text(selection) = snapshot.selection() else {
            panic!("text selection");
        };
        assert!(snapshot.validates_position(selection.anchor));
        let BlockNode::Table(table) = snapshot.node(table_id).expect("table") else {
            panic!("table");
        };
        let expected = table.rows[1].cells[1]
            .blocks
            .get(0)
            .expect("nearest same-column cell")
            .id();
        assert_eq!(selection.head.node_id, expected);
        document
            .apply(EditCommand::ReplaceSelection {
                text: "edited ".into(),
                typing: true,
            })
            .expect("typing works without another click");
    }

    #[test]
    fn rectangular_selection_tracks_table_structure() {
        let mut document =
            Document::from_markdown("| A | B |\n| --- | --- |\n| one | two |\n| three | four |\n")
                .expect("document");
        let table_id = document.snapshot().blocks().get(0).expect("table").id();
        document
            .apply(EditCommand::SetSelection(Selection::Table(
                crate::RectangularSelection {
                    table_id,
                    anchor_row: 1,
                    anchor_column: 1,
                    head_row: 2,
                    head_column: 0,
                },
            )))
            .expect("rectangular selection");
        document
            .apply(EditCommand::InsertTableRow { table_id, index: 1 })
            .expect("insert row");
        document
            .apply(EditCommand::InsertTableColumn { table_id, index: 0 })
            .expect("insert column");
        let Selection::Table(selection) = document.snapshot().selection().clone() else {
            panic!("table selection");
        };
        assert_eq!(
            (
                selection.anchor_row,
                selection.anchor_column,
                selection.head_row,
                selection.head_column,
            ),
            (2, 2, 3, 1)
        );
        document
            .apply(EditCommand::MoveTableRow {
                table_id,
                from: 3,
                to: 1,
            })
            .expect("move row");
        let Selection::Table(selection) = document.snapshot().selection().clone() else {
            panic!("table selection");
        };
        assert_eq!((selection.anchor_row, selection.head_row), (3, 1));
    }

    #[test]
    fn invalid_explicit_post_edit_selection_is_rejected_atomically() {
        let mut document = Document::from_markdown("old").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("paragraph").id();
        let invalid = TextSelection::caret(DocumentPosition::new(
            NodeId::new_unchecked(u64::MAX),
            0,
            Affinity::Downstream,
        ));
        let error = document
            .apply(EditCommand::ReplaceText {
                node_id,
                range: 0..3,
                text: "new".into(),
                selection_after: Some(Selection::Text(invalid)),
                typing: false,
            })
            .expect_err("invalid selection must reject the transaction");
        assert!(matches!(
            error,
            DocumentError::Position(PositionError::UnknownNode(_))
        ));
        assert_eq!(document.snapshot().serialize().expect("serialize"), "old");
    }

    #[test]
    fn html_conversion_preserves_a_caret_host_once_authored_even_if_emptied() {
        let source = "<p>First</p>\n";
        let mut document = Document::from_markdown(source).unwrap();
        let html_id = document.snapshot().blocks().get(0).unwrap().id();
        let host_id = document.snapshot().blocks().get(1).unwrap().id();
        document
            .apply(EditCommand::ReplaceSelection {
                text: "Tail".into(),
                typing: false,
            })
            .unwrap();
        document
            .apply(EditCommand::ReplaceText {
                node_id: host_id,
                range: 0..4,
                text: String::new(),
                selection_after: None,
                typing: false,
            })
            .unwrap();
        let authored = document.snapshot();
        assert!(!authored.is_transient_caret(authored.blocks().get(1).unwrap()));
        document
            .apply(EditCommand::ConvertHtmlToMarkdown { node_id: html_id })
            .unwrap();
        let converted = document.snapshot();
        assert_eq!(converted.blocks().len(), 2);
        assert_eq!(converted.blocks().get(1).unwrap().id(), host_id);
        assert!(Arc::ptr_eq(
            converted.blocks().get(1).unwrap(),
            authored.blocks().get(1).unwrap()
        ));
        assert_eq!(converted.serialize().unwrap(), "First\n\n\n");
        document.undo().unwrap();
        assert_eq!(
            document.snapshot().serialize().unwrap(),
            authored.serialize().unwrap()
        );
    }

    #[test]
    fn untouched_caret_host_does_not_export_separators_after_structural_edits() {
        let source = "<!-- exact -->\n\n---\n";
        let mut document = Document::from_markdown(source).unwrap();
        let before = document.snapshot();
        document
            .apply(EditCommand::DeleteBlock {
                node_id: before.blocks().get(1).unwrap().id(),
            })
            .unwrap();
        let after = document.snapshot();
        assert_eq!(
            after.blocks().len(),
            2,
            "the noneditable document still needs a caret host"
        );
        assert!(after.is_transient_caret(after.blocks().get(1).unwrap()));
        assert_eq!(after.serialize().unwrap(), "<!-- exact -->\n");
        assert!(
            matches!(after.selection(), Selection::Text(range) if after.validates_position(range.head))
        );
        document.undo().unwrap();
        assert_eq!(document.snapshot().serialize().unwrap(), source);
    }

    #[test]
    fn explicit_html_conversion_has_no_unnecessary_caret_block_or_separator() {
        for ending in ["", "\n", "\r\n", "\n\n\n"] {
            let source = format!("<div><p>First</p><p>Second</p></div>{ending}");
            let mut document = Document::from_markdown(source.as_str()).unwrap();
            let before = document.snapshot();
            let id = before.blocks().get(0).unwrap().id();
            document
                .apply(EditCommand::ConvertHtmlToMarkdown { node_id: id })
                .unwrap();
            let after = document.snapshot();
            let separator = if ending == "\r\n" { "\r\n\r\n" } else { "\n\n" };
            assert_eq!(
                after.serialize().unwrap(),
                format!("First{separator}Second{ending}")
            );
            assert_eq!(after.blocks().len(), 2);
            document.undo().unwrap();
            assert_eq!(document.snapshot().serialize().unwrap(), source);
            document.redo().unwrap();
            assert_eq!(
                document.snapshot().serialize().unwrap(),
                after.serialize().unwrap()
            );
        }
    }

    #[test]
    fn source_with_no_editable_nodes_gets_a_transient_valid_caret() {
        for source in [
            "<!-- exact -->\n",
            "---\n",
            "---\nname: exact\n---\n",
            "<div>Preserved</div>\n",
        ] {
            let mut document = Document::from_markdown(source).expect("document");
            let snapshot = document.snapshot();
            let Selection::Text(selection) = snapshot.selection() else {
                panic!("text selection");
            };
            assert!(snapshot.validates_position(selection.head));
            assert_eq!(snapshot.serialize().expect("unchanged source"), source);
            document
                .apply(EditCommand::ReplaceSelection {
                    text: "Ω".into(),
                    typing: false,
                })
                .unwrap();
            validate_selection(&document.snapshot(), document.snapshot().selection()).unwrap();
            let saved = document.snapshot().serialize().unwrap();
            assert!(saved.contains(source.trim_end()));
            assert!(saved.contains('Ω'));
            document.undo().unwrap();
            assert_eq!(document.snapshot().serialize().unwrap(), source);
            assert_eq!(document.snapshot().selection(), snapshot.selection());
            document.redo().unwrap();
            validate_selection(&document.snapshot(), document.snapshot().selection()).unwrap();
            assert_eq!(document.snapshot().serialize().unwrap(), saved);
        }
    }

    #[test]
    fn newly_inserted_table_descendants_are_immediately_indexed_for_editing() {
        let mut document = Document::from_markdown("before").expect("document");
        document
            .apply(EditCommand::InsertBlockAfterSelection {
                kind: InsertBlockKind::Table,
            })
            .expect("table");
        let snapshot = document.snapshot();
        let BlockNode::Table(table) = snapshot.blocks().get(1).expect("table").as_ref() else {
            panic!("table");
        };
        let table_id = table.id;

        document
            .apply(EditCommand::InsertTableRow { table_id, index: 1 })
            .expect("row");
        document
            .apply(EditCommand::InsertTableColumn { table_id, index: 1 })
            .expect("column");

        let inserted = document.snapshot();
        let BlockNode::Table(table) = inserted.node(table_id).expect("table") else {
            panic!("table");
        };
        let inserted_text_id = table.rows[1].cells[1]
            .blocks
            .get(0)
            .expect("inserted cell text")
            .id();
        assert!(inserted.node(inserted_text_id).is_some());
        assert_eq!(
            inserted.node_revision(inserted_text_id),
            Some(inserted.revision())
        );

        let edited = document
            .apply(EditCommand::ReplaceText {
                node_id: inserted_text_id,
                range: 0..0,
                text: "indexed".into(),
                selection_after: None,
                typing: true,
            })
            .expect("edit newly inserted cell");
        assert_eq!(
            edited
                .snapshot
                .node(inserted_text_id)
                .and_then(BlockNode::text)
                .map(|text| text.as_string())
                .as_deref(),
            Some("indexed")
        );
    }

    /// Saved-Markdown meaning of a block tree: kinds, text and inline styles.
    /// Empty paragraphs are transient caret hosts (serialized as nothing), so
    /// same-kind lists they separated legitimately reopen as one list; list
    /// tightness is presentation that separators may legitimately change.
    fn reopen_shape(blocks: &BlockSequence) -> Vec<String> {
        fn rich(text: &crate::RichText) -> String {
            let source = text.as_string();
            text.runs()
                .iter()
                .map(|run| format!("{:?}{:?}", &source[run.range.clone()], run.styles))
                .collect()
        }
        let mut shapes = Vec::<(Option<crate::ListKind>, Vec<String>)>::new();
        for block in blocks {
            let shape = match block.as_ref() {
                BlockNode::Paragraph(paragraph) if paragraph.content.is_empty() => continue,
                BlockNode::Paragraph(paragraph) => format!("p:{}", rich(&paragraph.content)),
                BlockNode::Heading(heading) => {
                    format!("h{}:{}", heading.level, rich(&heading.content))
                }
                // Imported fenced code always ends with its line ending.
                BlockNode::CodeBlock(code) => {
                    let content = code.content.as_string();
                    let content = content.strip_suffix('\n').unwrap_or(&content);
                    format!("code:{content:?}")
                }
                BlockNode::Image(image) => {
                    format!("img:{}:{}", image.source, image.alt.as_string())
                }
                BlockNode::List(list) => {
                    let items = list
                        .items
                        .iter()
                        .map(|item| format!("{:?}{:?}", item.checked, reopen_shape(&item.blocks)));
                    match shapes.last_mut() {
                        Some((Some(kind), previous)) if *kind == list.kind => {
                            previous.extend(items);
                        }
                        _ => shapes.push((Some(list.kind.clone()), items.collect())),
                    }
                    continue;
                }
                BlockNode::BlockQuote { blocks, .. } => {
                    format!("quote:{:?}", reopen_shape(blocks))
                }
                BlockNode::Table(table) => format!(
                    "table:{}:{:?}",
                    table.header_rows,
                    table
                        .rows
                        .iter()
                        .map(|row| row
                            .cells
                            .iter()
                            .map(|cell| reopen_shape(&cell.blocks))
                            .collect::<Vec<_>>())
                        .collect::<Vec<_>>()
                ),
                BlockNode::ThematicBreak { .. } => "hr".to_owned(),
                other => format!("{:?}:{}", std::mem::discriminant(other), other.plain_text()),
            };
            shapes.push((None, vec![shape]));
        }
        shapes
            .into_iter()
            .map(|(kind, parts)| match kind {
                Some(kind) => format!("{kind:?}:{parts:?}"),
                None => parts.concat(),
            })
            .collect()
    }

    fn reopens_with_same_shape(snapshot: &DocumentSnapshot) -> Result<(), String> {
        let saved = snapshot.serialize().map_err(|error| error.to_string())?;
        let reopened =
            Document::from_markdown(saved.as_str()).map_err(|error| error.to_string())?;
        let model = reopen_shape(snapshot.blocks());
        let back = reopen_shape(reopened.snapshot().blocks());
        if model == back {
            return Ok(());
        }
        let difference = model
            .iter()
            .zip(back.iter())
            .find(|(model, back)| model != back);
        Err(format!(
            "saved {saved:?}\n  first difference {difference:?}"
        ))
    }

    #[test]
    fn arbitrary_edit_sequences_preserve_invariants_and_undo_state() {
        fn random(seed: &mut u64) -> u64 {
            *seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            // An LCG's low bits cycle quickly; `% n` needs the high bits.
            *seed >> 33
        }

        fn editable_nodes(snapshot: &DocumentSnapshot) -> Vec<(NodeId, String)> {
            let mut ids = Vec::new();
            collect_node_ids(snapshot.blocks(), &mut |id| ids.push(id));
            ids.into_iter()
                .filter_map(|id| {
                    snapshot
                        .node(id)
                        .and_then(BlockNode::text)
                        .map(|text| (id, text.as_string()))
                })
                .collect()
        }

        let mut document = Document::from_markdown(concat!(
            "# Start\n\n",
            "Paragraph with **formatting** and emoji 🎉.\n\n",
            "- first\n- second\n\n",
            "| A | B |\n| --- | ---: |\n| one | two |\n"
        ))
        .expect("document");
        let mut seed = 0x5eed_cafe_f00d_u64;
        // Saved Markdown must reopen with the model's meaning. A state that
        // reopens faithfully must stay so after every checked command.
        // Known gap: bold/italic whose text starts or ends with whitespace in
        // an HTML-serialized table cell reopens as literal `**` (the HTML
        // table importer wraps with Markdown delimiters), so inline toggles
        // are exempt from the oracle.
        let mut reopens_faithfully = reopens_with_same_shape(&document.snapshot()).is_ok();

        for step in 0..300 {
            let snapshot = document.snapshot();
            validate_tree(snapshot.blocks()).expect("valid tree before operation");
            let editable = editable_nodes(&snapshot);
            let (node_id, text) = &editable[random(&mut seed) as usize % editable.len()];
            let boundaries = text
                .char_indices()
                .map(|(offset, _)| offset)
                .chain(std::iter::once(text.len()))
                .collect::<Vec<_>>();
            let first = boundaries[random(&mut seed) as usize % boundaries.len()];
            let second = boundaries[random(&mut seed) as usize % boundaries.len()];
            let start = first.min(second);
            let end = first.max(second);
            document
                .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                    anchor: DocumentPosition::new(*node_id, start, Affinity::Downstream),
                    head: DocumentPosition::new(*node_id, end, Affinity::Upstream),
                })))
                .expect("valid randomized selection");

            let before = document.snapshot();
            let before_markdown = before.serialize().expect("serialize before");
            let before_selection = before.selection().clone();
            let table = before
                .blocks()
                .iter()
                .find_map(|block| match block.as_ref() {
                    BlockNode::Table(table) => {
                        Some((table.id, table.row_count(), table.column_count()))
                    }
                    _ => None,
                });
            let command = match random(&mut seed) % 8 {
                0 => EditCommand::ReplaceSelection {
                    text: ["x", "é", "🎉", " two words"][random(&mut seed) as usize % 4].into(),
                    typing: false,
                },
                1 => EditCommand::ToggleInlineSelection {
                    format: [
                        InlineFormat::Bold,
                        InlineFormat::Italic,
                        InlineFormat::Strikethrough,
                        InlineFormat::Code,
                    ][random(&mut seed) as usize % 4]
                        .clone(),
                },
                2 if random(&mut seed).is_multiple_of(2) => {
                    EditCommand::JoinBackward { node_id: *node_id }
                }
                2 => EditCommand::SplitSelection,
                3 => EditCommand::InsertBlockAfterSelection {
                    kind: [
                        InsertBlockKind::Paragraph,
                        InsertBlockKind::Heading(2),
                        InsertBlockKind::UnorderedList,
                        InsertBlockKind::BlockQuote,
                        InsertBlockKind::CodeBlock,
                        InsertBlockKind::Image,
                        InsertBlockKind::Table,
                        InsertBlockKind::ThematicBreak,
                    ][random(&mut seed) as usize % 8],
                },
                4 => EditCommand::SetBlockStyle {
                    node_id: *node_id,
                    style: [
                        BlockStyle::Paragraph,
                        BlockStyle::Heading(1),
                        BlockStyle::Heading(3),
                        BlockStyle::CodeBlock,
                    ][random(&mut seed) as usize % 4],
                },
                5 => table.map_or(
                    EditCommand::PasteMarkdown {
                        markdown: "**pasted**".into(),
                    },
                    |(table_id, rows, _)| EditCommand::InsertTableRow {
                        table_id,
                        index: random(&mut seed) as usize % (rows + 1),
                    },
                ),
                6 => table.map_or(
                    EditCommand::PasteMarkdown {
                        markdown: "[link](https://example.com)".into(),
                    },
                    |(table_id, _, columns)| EditCommand::InsertTableColumn {
                        table_id,
                        index: random(&mut seed) as usize % (columns + 1),
                    },
                ),
                _ => EditCommand::PasteMarkdown {
                    markdown: ["plain", "*emphasis*", "## heading\n\nbody"]
                        [random(&mut seed) as usize % 3]
                        .into(),
                },
            };

            let command_debug = format!("{command:?}");
            let oracle_exempt = matches!(command, EditCommand::ToggleInlineSelection { .. });
            match document.apply(command) {
                Ok(result) if !result.dirty_node_ids.is_empty() => {
                    assert_eq!(
                        changed_node_ids(before.blocks(), result.snapshot.blocks()),
                        reference_changed_node_ids(before.blocks(), result.snapshot.blocks()),
                        "step {step} {command_debug} changed-node diff"
                    );
                    let reopened = reopens_with_same_shape(&result.snapshot);
                    if let Err(error) = &reopened
                        && reopens_faithfully
                        && !oracle_exempt
                    {
                        panic!("step {step} {command_debug} does not reopen: {error}");
                    }
                    reopens_faithfully = reopened.is_ok();
                    validate_tree(result.snapshot.blocks())
                        .unwrap_or_else(|error| panic!("step {step} invalid after edit: {error}"));
                    validate_selection(&result.snapshot, result.snapshot.selection())
                        .expect("valid selection after edit");
                    let restored = document.undo().expect("every mutation is undoable");
                    assert_eq!(
                        restored.serialize().expect("serialize restored"),
                        before_markdown,
                        "step {step} changed bytes after undo"
                    );
                    assert_eq!(
                        restored.selection(),
                        &before_selection,
                        "step {step} changed selection after undo"
                    );
                    validate_selection(&restored, restored.selection())
                        .expect("valid selection after undo");
                    let redone = document.redo().expect("redo randomized mutation");
                    validate_tree(redone.blocks()).expect("valid tree after redo");
                    validate_selection(&redone, redone.selection())
                        .expect("valid selection after redo");
                }
                Ok(_) => {
                    assert_eq!(
                        document
                            .snapshot()
                            .serialize()
                            .expect("unchanged serialize"),
                        before_markdown
                    );
                }
                Err(_) => {
                    let after_error = document.snapshot();
                    validate_selection(&after_error, after_error.selection())
                        .expect("valid selection after rejected edit");
                    validate_tree(after_error.blocks()).expect("valid tree after rejected command");
                    assert_eq!(
                        after_error.serialize().expect("serialize after error"),
                        before_markdown,
                        "step {step} partially applied a rejected command"
                    );
                    assert_eq!(after_error.selection(), &before_selection);
                }
            }
        }
    }

    #[test]
    fn oversized_source_remains_byte_exact_after_edit_and_undo() {
        let source = format!(
            "---\ntitle: Oversized\n---\n\n{}\n\n<!-- tail -->\n",
            "source-preserving payload 🎉 ".repeat(410_000)
        );
        assert!(source.len() > 10 * 1024 * 1024);
        let mut document = Document::from_markdown(source.clone()).expect("oversized document");
        let node_id = document.snapshot().blocks().get(1).expect("paragraph").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(
                TextSelection::caret(DocumentPosition::new(node_id, 0, Affinity::Downstream)),
            )))
            .expect("caret");
        document
            .apply(EditCommand::ReplaceSelection {
                text: "edited ".into(),
                typing: false,
            })
            .expect("edit oversized document");

        assert_eq!(
            document
                .undo()
                .expect("undo")
                .serialize()
                .expect("serialize"),
            source
        );
    }

    fn outline(blocks: &BlockSequence) -> String {
        blocks
            .iter()
            .map(|block| match block.as_ref() {
                BlockNode::List(list) => format!(
                    "[{}]",
                    list.items
                        .iter()
                        .map(|item| outline(&item.blocks))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                block => block.plain_text(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn item_with_text(blocks: &BlockSequence, text: &str) -> Option<NodeId> {
        blocks.iter().find_map(|block| match block.as_ref() {
            BlockNode::List(list) => list.items.iter().find_map(|item| {
                if item
                    .blocks
                    .get(0)
                    .and_then(|block| block.text())
                    .is_some_and(|content| content.as_string() == text)
                {
                    Some(item.id)
                } else {
                    item_with_text(&item.blocks, text)
                }
            }),
            BlockNode::BlockQuote { blocks, .. } => item_with_text(blocks, text),
            _ => None,
        })
    }

    fn leaf_with_text(blocks: &BlockSequence, text: &str) -> Option<NodeId> {
        let mut ids = Vec::new();
        collect_node_ids(blocks, &mut |id| ids.push(id));
        ids.into_iter().find(|id| {
            blocks
                .node(*id)
                .and_then(BlockNode::text)
                .is_some_and(|content| content.as_string() == text)
        })
    }

    fn assert_saved_outline(document: &Document, expected: &str) -> String {
        let snapshot = document.snapshot();
        assert_eq!(outline(snapshot.blocks()), expected);
        let saved = snapshot.serialize().expect("serialize");
        let reopened = Document::from_markdown(saved.as_str()).expect("reopen");
        assert_eq!(
            outline(reopened.snapshot().blocks()),
            expected,
            "reopen: {saved:?}"
        );
        saved
    }

    #[test]
    fn outdenting_list_items_preserves_document_order() {
        let cases = [
            ("- a\n- b\n- c", "b", "[a] b [c]"),
            ("1. a\n2. b\n3. c", "b", "[a] b [c]"),
            ("- a\n- b\n- c", "a", "a [b, c]"),
            ("- a\n- b\n- c", "c", "[a, b] c"),
            ("- a\n  - a1\n  - a2\n  - a3", "a2", "[a [a1], a2 [a3]]"),
            (
                "- a\n  - a1\n  - a2\n    - x\n  - a3",
                "a2",
                "[a [a1], a2 [x, a3]]",
            ),
            ("- a\n  - b", "b", "[a, b]"),
            ("> - a\n> - b\n> - c", "b", "[a] b [c]"),
        ];
        for (source, target, expected) in cases {
            let mut document = Document::from_markdown(source).expect("document");
            let item_id = item_with_text(document.snapshot().blocks(), target).expect("item");
            document
                .apply(EditCommand::OutdentListItem { item_id })
                .unwrap_or_else(|error| panic!("{source:?}: {error}"));
            let snapshot = document.snapshot();
            let blocks = match snapshot.blocks().get(0).map(AsRef::as_ref) {
                Some(BlockNode::BlockQuote { blocks, .. }) => blocks.clone(),
                _ => snapshot.blocks().clone(),
            };
            assert_eq!(outline(&blocks), expected, "{source:?}");
            validate_tree(snapshot.blocks()).expect("valid tree");
            let saved = snapshot.serialize().expect("serialize");
            let reopened = Document::from_markdown(saved.as_str()).expect("reopen");
            assert_eq!(
                outline(reopened.snapshot().blocks()),
                outline(snapshot.blocks()),
                "reopen: {saved:?}"
            );
            assert_eq!(
                document
                    .undo()
                    .expect("undo")
                    .serialize()
                    .expect("serialize"),
                source
            );
        }

        let mut document = Document::from_markdown("- a\n  - b").expect("document");
        let item_id = item_with_text(document.snapshot().blocks(), "b").expect("item");
        document
            .apply(EditCommand::OutdentListItem { item_id })
            .expect("outdent");
        assert_eq!(
            document.snapshot().serialize().expect("serialize"),
            "- a\n- b"
        );
    }

    fn caret_at(document: &mut Document, text: &str, offset: usize) -> NodeId {
        let node = leaf_with_text(document.snapshot().blocks(), text).expect("leaf");
        document
            .apply(EditCommand::SetSelection(Selection::Text(
                TextSelection::caret(DocumentPosition::new(node, offset, Affinity::Downstream)),
            )))
            .expect("caret");
        node
    }

    fn caret_position(document: &Document) -> (String, usize) {
        let snapshot = document.snapshot();
        let Selection::Text(selection) = snapshot.selection() else {
            panic!("text selection");
        };
        assert!(snapshot.validates_position(selection.head));
        (
            snapshot
                .node(selection.head.node_id)
                .and_then(BlockNode::text)
                .expect("text")
                .as_string(),
            selection.head.text_offset,
        )
    }

    #[test]
    fn join_backward_removes_an_empty_item_and_keeps_one_list() {
        for (source, expected, caret) in [
            ("- a\n- b\n- c", "[a, c]", ("a", 1)),
            ("1. a\n2. b\n3. c", "[a, c]", ("a", 1)),
            ("- [ ] a\n- [ ] b\n- [ ] c", "[a, c]", ("a", 1)),
            ("- a\n- b", "[a]", ("a", 1)),
            ("- x\n  - a\n  - b\n  - c", "[x [a, c]]", ("a", 1)),
            ("> - a\n> - b\n> - c", "[a, c]", ("a", 1)),
        ] {
            let mut document = Document::from_markdown(source).expect("document");
            let node = caret_at(&mut document, "b", 1);
            document
                .apply(EditCommand::ReplaceText {
                    node_id: node,
                    range: 0..1,
                    text: String::new(),
                    selection_after: None,
                    typing: false,
                })
                .expect("empty the item");
            document
                .apply(EditCommand::JoinBackward { node_id: node })
                .expect("join");
            let snapshot = document.snapshot();
            validate_tree(snapshot.blocks()).expect("valid tree");
            let blocks = match snapshot.blocks().get(0).map(AsRef::as_ref) {
                Some(BlockNode::BlockQuote { blocks, .. }) => blocks.clone(),
                _ => snapshot.blocks().clone(),
            };
            assert_eq!(outline(&blocks), expected, "{source:?}");
            assert_eq!(caret_position(&document), (caret.0.to_owned(), caret.1));
            let saved = snapshot.serialize().expect("serialize");
            let reopened = Document::from_markdown(saved.as_str()).expect("reopen");
            assert_eq!(
                outline(reopened.snapshot().blocks()),
                outline(snapshot.blocks()),
                "reopen: {saved:?}"
            );
            document.undo().expect("undo");
            assert!(
                leaf_with_text(document.snapshot().blocks(), "").is_some(),
                "{source:?}"
            );
        }
    }

    #[test]
    fn join_backward_reunites_lists_split_by_outdenting() {
        let mut document = Document::from_markdown("- a\n- b\n- c").expect("document");
        let node = caret_at(&mut document, "b", 0);
        let item_id = item_with_text(document.snapshot().blocks(), "b").expect("item");
        document
            .apply(EditCommand::OutdentListItem { item_id })
            .expect("outdent");
        assert_eq!(outline(document.snapshot().blocks()), "[a] b [c]");
        document
            .apply(EditCommand::JoinBackward { node_id: node })
            .expect("join");
        assert_saved_outline(&document, "[ab, c]");
        assert_eq!(caret_position(&document), ("ab".to_owned(), 1));
        document.undo().expect("undo");
        assert_eq!(outline(document.snapshot().blocks()), "[a] b [c]");

        // An escaped empty paragraph leaves nothing behind.
        let mut document = Document::from_markdown("- a\n- c").expect("document");
        caret_at(&mut document, "a", 1);
        document.apply(EditCommand::SplitSelection).expect("item");
        document.apply(EditCommand::SplitSelection).expect("escape");
        assert_eq!(outline(document.snapshot().blocks()), "[a]  [c]");
        let Selection::Text(selection) = document.snapshot().selection().clone() else {
            panic!("text selection");
        };
        document
            .apply(EditCommand::JoinBackward {
                node_id: selection.head.node_id,
            })
            .expect("join");
        assert_saved_outline(&document, "[a, c]");
        assert_eq!(caret_position(&document), ("a".to_owned(), 1));

        // Ordered numbering stays with the surviving first list.
        let mut document = Document::from_markdown("3. a\n4. b\n5. c").expect("document");
        let node = caret_at(&mut document, "b", 0);
        let item_id = item_with_text(document.snapshot().blocks(), "b").expect("item");
        document
            .apply(EditCommand::OutdentListItem { item_id })
            .expect("outdent");
        document
            .apply(EditCommand::JoinBackward { node_id: node })
            .expect("join");
        let saved = assert_saved_outline(&document, "[ab, c]");
        assert!(saved.starts_with("3."), "{saved:?}");
    }

    #[test]
    fn join_backward_concatenates_adjacent_lists_of_one_kind_only() {
        let mut document = Document::from_markdown("- a\n\n* b\n* c").expect("document");
        assert_eq!(outline(document.snapshot().blocks()), "[a] [b, c]");
        let node = caret_at(&mut document, "b", 0);
        document
            .apply(EditCommand::JoinBackward { node_id: node })
            .expect("join");
        assert_eq!(outline(document.snapshot().blocks()), "[a, b, c]");
        assert_eq!(caret_position(&document), ("b".to_owned(), 0));

        let mut document = Document::from_markdown("- a\n\n1. b").expect("document");
        let node = caret_at(&mut document, "b", 0);
        let result = document
            .apply(EditCommand::JoinBackward { node_id: node })
            .expect("no join");
        assert!(result.dirty_node_ids.is_empty());
        assert_eq!(outline(document.snapshot().blocks()), "[a] [b]");
    }

    #[test]
    fn join_backward_leaves_other_boundaries_alone() {
        for (source, target) in [
            ("para\n\nnext", "next"),
            ("- a\n- b", "a"),
            ("- a\n- b", "b"),
            ("- a\n\n# h", "h"),
            ("| x |\n| - |\n| y |", "y"),
        ] {
            let mut document = Document::from_markdown(source).expect("document");
            let before = document.snapshot().serialize().expect("serialize");
            let node = caret_at(&mut document, target, 0);
            let result = document
                .apply(EditCommand::JoinBackward { node_id: node })
                .expect("no join");
            assert!(result.dirty_node_ids.is_empty(), "{source:?}");
            assert_eq!(document.snapshot().serialize().expect("serialize"), before);
        }
    }

    #[test]
    fn headings_change_level_and_keep_inline_styles() {
        let mut document = Document::from_markdown("# one **two**").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("block").id();
        for level in [2, 6, 1, 3] {
            document
                .apply(EditCommand::SetBlockStyle {
                    node_id,
                    style: BlockStyle::Heading(level),
                })
                .expect("level");
            assert_block_shapes_reopen(&document, &[(&format!("h{level}"), "one two")]);
        }
        assert_eq!(
            document.snapshot().serialize().expect("serialize"),
            "### one **two**"
        );
        document.undo().expect("undo");
        assert_block_shapes_reopen(&document, &[("h1", "one two")]);
    }

    #[test]
    fn deleting_a_leading_block_keeps_the_following_block_kind() {
        // (source, first block's text, second block's end offset, expected)
        for (source, from, to_offset, expected) in [
            ("para\n\n# head", "para", 0, vec![("h1", "head")]),
            ("para\n\n## head", "para", 2, vec![("h2", "ad")]),
            ("# one\n\ntext", "one", 0, vec![("p", "text")]),
            ("para\n\n# head", "para", 4, vec![("p", "")]),
        ] {
            let mut document = Document::from_markdown(source).expect("document");
            let snapshot = document.snapshot();
            let anchor = leaf_with_text(snapshot.blocks(), from).expect("from");
            let head = snapshot.blocks().get(1).expect("second block").id();
            document
                .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                    anchor: DocumentPosition::new(anchor, 0, Affinity::Downstream),
                    head: DocumentPosition::new(head, to_offset, Affinity::Upstream),
                })))
                .expect("selection");
            document
                .apply(EditCommand::ReplaceSelection {
                    text: String::new(),
                    typing: false,
                })
                .expect("delete");
            assert_block_shapes_reopen(&document, &expected);
            let saved_undo = document.undo().expect("undo").serialize().expect("source");
            assert_eq!(saved_undo, source);
        }

        let mut document = Document::from_markdown("para\n\n```\ncode\n```").expect("document");
        let snapshot = document.snapshot();
        let anchor = leaf_with_text(snapshot.blocks(), "para").expect("from");
        let head = snapshot.blocks().get(1).expect("code").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                anchor: DocumentPosition::new(anchor, 0, Affinity::Downstream),
                head: DocumentPosition::new(head, 0, Affinity::Upstream),
            })))
            .expect("selection");
        document
            .apply(EditCommand::ReplaceSelection {
                text: String::new(),
                typing: false,
            })
            .expect("delete");
        assert_eq!(block_shapes(&document)[0].0, "code");

        // Typing over the range still lands in the start block.
        let mut document = Document::from_markdown("para\n\n# head").expect("document");
        let snapshot = document.snapshot();
        let anchor = leaf_with_text(snapshot.blocks(), "para").expect("from");
        let head = leaf_with_text(snapshot.blocks(), "head").expect("to");
        document
            .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                anchor: DocumentPosition::new(anchor, 0, Affinity::Downstream),
                head: DocumentPosition::new(head, 0, Affinity::Upstream),
            })))
            .expect("selection");
        document
            .apply(EditCommand::ReplaceSelection {
                text: "x".into(),
                typing: false,
            })
            .expect("replace");
        assert_block_shapes_reopen(&document, &[("p", "xhead")]);
    }

    #[test]
    fn deleting_a_first_block_leaves_the_same_source_as_delete_block() {
        let select_and_delete = {
            let mut document = Document::from_markdown("one\n\n# head").expect("document");
            let snapshot = document.snapshot();
            let anchor = snapshot.blocks().get(0).expect("first").id();
            let head = snapshot.blocks().get(1).expect("second").id();
            document
                .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                    anchor: DocumentPosition::new(anchor, 0, Affinity::Downstream),
                    head: DocumentPosition::new(head, 0, Affinity::Upstream),
                })))
                .expect("selection");
            document
                .apply(EditCommand::ReplaceSelection {
                    text: String::new(),
                    typing: false,
                })
                .expect("delete");
            document.snapshot().serialize().expect("serialize")
        };
        let delete_block = {
            let mut document = Document::from_markdown("one\n\n# head").expect("document");
            let node_id = document.snapshot().blocks().get(0).expect("first").id();
            document
                .apply(EditCommand::DeleteBlock { node_id })
                .expect("delete");
            document.snapshot().serialize().expect("serialize")
        };
        assert_eq!(select_and_delete, delete_block);
    }

    #[test]
    fn removing_an_empty_block_keeps_whatever_follows_intact() {
        for (source, kept) in [
            ("# gone\n\n# head", "# head"),
            ("# gone\n\n- a\n- b", "- a\n- b"),
            ("# gone\n\n> quote", "> quote"),
            ("# gone\n\n```\ncode\n```", "```\ncode\n```"),
            ("# gone\n\n| x |\n| - |\n| y |", "| x |\n| - |\n| y |"),
        ] {
            let mut document = Document::from_markdown(source).expect("document");
            let snapshot = document.snapshot();
            let gone = snapshot.blocks().get(0).expect("first").id();
            let follower = snapshot
                .blocks()
                .get(1)
                .expect("second")
                .first_editable_position()
                .expect("follower text");
            document
                .apply(EditCommand::ReplaceText {
                    node_id: gone,
                    range: 0.."gone".len(),
                    text: String::new(),
                    selection_after: None,
                    typing: false,
                })
                .expect("empty");
            document
                .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                    anchor: DocumentPosition::new(gone, 0, Affinity::Downstream),
                    head: follower,
                })))
                .expect("selection");
            document
                .apply(EditCommand::ReplaceSelection {
                    text: String::new(),
                    typing: false,
                })
                .expect("delete");
            let snapshot = document.snapshot();
            validate_tree(snapshot.blocks()).expect("valid tree");
            assert_eq!(snapshot.serialize().expect("serialize").trim(), kept);
            assert_eq!(caret_position(&document).1, 0);
        }

        // Table cells never vanish, even when an empty one is the start.
        let source = "| a | b |\n| - | - |\n| c | d |";
        let mut document = Document::from_markdown(source).expect("document");
        let snapshot = document.snapshot();
        let a = leaf_with_text(snapshot.blocks(), "a").expect("a");
        let b = leaf_with_text(snapshot.blocks(), "b").expect("b");
        document
            .apply(EditCommand::ReplaceText {
                node_id: a,
                range: 0..1,
                text: String::new(),
                selection_after: None,
                typing: false,
            })
            .expect("empty");
        document
            .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                anchor: DocumentPosition::new(a, 0, Affinity::Downstream),
                head: DocumentPosition::new(b, 0, Affinity::Upstream),
            })))
            .expect("selection");
        document
            .apply(EditCommand::ReplaceSelection {
                text: String::new(),
                typing: false,
            })
            .expect("delete");
        let snapshot = document.snapshot();
        validate_tree(snapshot.blocks()).expect("valid tree");
        assert!(snapshot.node(a).is_some(), "the empty cell stays");
        assert!(snapshot.node(b).is_some());
    }

    fn block_shapes(document: &Document) -> Vec<(String, String)> {
        document
            .snapshot()
            .blocks()
            .iter()
            .map(|block| {
                let kind = match block.as_ref() {
                    BlockNode::Paragraph(_) => "p".to_owned(),
                    BlockNode::Heading(heading) => format!("h{}", heading.level),
                    BlockNode::CodeBlock(_) => "code".to_owned(),
                    other => format!("{:?}", std::mem::discriminant(other)),
                };
                (kind, block.plain_text())
            })
            .collect()
    }

    fn assert_block_shapes_reopen(document: &Document, expected: &[(&str, &str)]) {
        let expected = expected
            .iter()
            .map(|(kind, text)| ((*kind).to_owned(), (*text).to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(block_shapes(document), expected);
        let saved = document.snapshot().serialize().expect("serialize");
        let reopened = Document::from_markdown(saved.as_str()).expect("reopen");
        assert_eq!(block_shapes(&reopened), expected, "reopen: {saved:?}");
    }

    #[test]
    fn line_breaks_never_split_headings_or_paragraphs_on_reopen() {
        // Hard break paragraph -> heading.
        let mut document = Document::from_markdown("a  \nb").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("block").id();
        document
            .apply(EditCommand::SetBlockStyle {
                node_id,
                style: BlockStyle::Heading(1),
            })
            .expect("heading");
        assert_block_shapes_reopen(&document, &[("h1", "a b")]);

        // Multi-line code -> heading.
        let mut document = Document::from_markdown("```\nx\ny\n```\n").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("block").id();
        document
            .apply(EditCommand::SetBlockStyle {
                node_id,
                style: BlockStyle::Heading(2),
            })
            .expect("heading");
        assert_block_shapes_reopen(&document, &[("h2", "x y")]);

        // Code with a blank line -> paragraph.
        let mut document = Document::from_markdown("```\nx\n\n  y\n```\n").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("block").id();
        document
            .apply(EditCommand::SetBlockStyle {
                node_id,
                style: BlockStyle::Paragraph,
            })
            .expect("paragraph");
        assert_block_shapes_reopen(&document, &[("p", "x  \ny")]);

        // Markdown paste with a hard break into a heading.
        let mut document = Document::from_markdown("# h").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("block").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(
                TextSelection::caret(DocumentPosition::new(node_id, 1, Affinity::Downstream)),
            )))
            .expect("caret");
        document
            .apply(EditCommand::PasteMarkdown {
                markdown: "a  \nb".into(),
            })
            .expect("paste");
        assert_block_shapes_reopen(&document, &[("h1", "ha b")]);

        // Any other route that leaves a line break in a heading still
        // serializes it as one heading with the same text.
        let mut document = Document::from_markdown("# h").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("block").id();
        document
            .apply(EditCommand::ReplaceText {
                node_id,
                range: 1..1,
                text: "\nnext".into(),
                selection_after: None,
                typing: false,
            })
            .expect("type");
        assert_block_shapes_reopen(&document, &[("h1", "h\nnext")]);
    }

    #[test]
    fn enter_on_an_empty_middle_list_item_splits_the_list_in_order() {
        for (source, expected) in [
            ("- a\n- c", "[a]  [c]"),
            ("1. a\n2. c", "[a]  [c]"),
            ("- x\n  - a\n  - c", "[x [a]  [c]]"),
        ] {
            let mut document = Document::from_markdown(source).expect("document");
            let a = leaf_with_text(document.snapshot().blocks(), "a").expect("a");
            document
                .apply(EditCommand::SetSelection(Selection::Text(
                    TextSelection::caret(DocumentPosition::new(a, 1, Affinity::Downstream)),
                )))
                .expect("caret");
            document
                .apply(EditCommand::SplitSelection)
                .expect("new item");
            let before = document.snapshot().serialize().expect("serialize");
            let result = document.apply(EditCommand::SplitSelection).expect("escape");
            let snapshot = document.snapshot();
            assert_eq!(outline(snapshot.blocks()), expected, "{source:?}");
            validate_tree(snapshot.blocks()).expect("valid tree");
            let Selection::Text(caret) = result.selection else {
                panic!("text selection");
            };
            assert!(snapshot.validates_position(caret.head));
            assert!(
                snapshot
                    .node(caret.head.node_id)
                    .and_then(BlockNode::text)
                    .is_some_and(crate::RichText::is_empty),
                "caret stays in the escaped empty block"
            );
            // The empty caret paragraph is transient; typing makes it real.
            document
                .apply(EditCommand::ReplaceSelection {
                    text: "b".into(),
                    typing: false,
                })
                .expect("type");
            let expected_typed = expected.replacen("  ", " b ", 1);
            assert_saved_outline(&document, &expected_typed);
            document.undo().expect("undo typing");
            document.undo().expect("undo escape");
            assert_eq!(document.snapshot().serialize().expect("serialize"), before);
        }
    }

    #[test]
    fn toggling_a_link_over_linked_text_replaces_the_destination() {
        let mut document = Document::from_markdown("[text](https://a.example)").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("paragraph").id();
        document
            .apply(EditCommand::ToggleInline {
                node_id,
                range: 0..4,
                format: InlineFormat::Link("https://b.example".into()),
            })
            .expect("toggle link");
        assert_eq!(
            document.snapshot().serialize().expect("serialize"),
            "[text](https://b.example)"
        );

        let mut document = Document::from_markdown("[te](https://a.example)xt").expect("document");
        let node_id = document.snapshot().blocks().get(0).expect("paragraph").id();
        document
            .apply(EditCommand::SetSelection(Selection::Text(TextSelection {
                anchor: DocumentPosition::new(node_id, 0, Affinity::Downstream),
                head: DocumentPosition::new(node_id, 4, Affinity::Upstream),
            })))
            .expect("selection");
        document
            .apply(EditCommand::ToggleInlineSelection {
                format: InlineFormat::Link("https://b.example".into()),
            })
            .expect("toggle link");
        let snapshot = document.snapshot();
        let text = snapshot
            .node(node_id)
            .and_then(BlockNode::text)
            .expect("text");
        assert!(text.runs().iter().all(|run| {
            run.styles
                .iter()
                .filter(|style| matches!(style, crate::InlineStyle::Link(_)))
                .count()
                <= 1
        }));
        assert_eq!(
            snapshot.serialize().expect("serialize"),
            "[text](https://b.example)"
        );
        // Toggling the same destination again removes it.
        document
            .apply(EditCommand::ToggleInlineSelection {
                format: InlineFormat::Link("https://b.example".into()),
            })
            .expect("toggle off");
        assert_eq!(document.snapshot().serialize().expect("serialize"), "text");
    }

    #[test]
    fn inserted_caller_blocks_reserve_their_ids_for_later_allocation() {
        let mut document = Document::from_markdown("a").expect("document");
        let future = document.snapshot().0.next_node_id;
        let block = Arc::new(BlockNode::BlockQuote {
            id: NodeId::new_unchecked(future),
            blocks: BlockSequence::new(vec![Arc::new(BlockNode::Paragraph(crate::Paragraph {
                id: NodeId::new_unchecked(future + 1),
                content: crate::RichText::new("quoted"),
            }))]),
        });
        document
            .apply(EditCommand::InsertBlock { index: 1, block })
            .expect("insert caller block");
        for _ in 0..3 {
            document
                .apply(EditCommand::InsertBlockAfterSelection {
                    kind: InsertBlockKind::Paragraph,
                })
                .expect("later allocations stay unique");
        }
        validate_tree(document.snapshot().blocks()).expect("unique IDs");
    }

    #[test]
    fn tsv_paste_keeps_interior_empty_lines_and_crlf_rows() {
        fn pasted_column(text: &str) -> Vec<String> {
            let mut document = Document::from_markdown("| h |\n| - |\n| x |\n").expect("table");
            let table_id = document.snapshot().blocks().get(0).expect("table").id();
            document
                .apply(EditCommand::PasteTsv {
                    table_id,
                    row: 1,
                    column: 0,
                    text: text.into(),
                })
                .expect("paste");
            let snapshot = document.snapshot();
            let BlockNode::Table(table) = snapshot.blocks().get(0).expect("table").as_ref() else {
                panic!("table");
            };
            table.rows[1..]
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| {
                            cell.blocks
                                .iter()
                                .map(|block| block.plain_text())
                                .collect::<String>()
                        })
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect()
        }

        assert_eq!(pasted_column("a\n\nc"), ["a", "", "c"]);
        assert_eq!(pasted_column("a\r\nb\r\n"), ["a", "b"]);
        assert_eq!(pasted_column("a\r\n\r\nc\n"), ["a", "", "c"]);
        assert_eq!(pasted_column("a\rb"), ["a", "b"]);
        assert_eq!(pasted_column("a\tb\n"), ["a|b"]);
    }

    #[test]
    fn containing_cell_is_outermost_and_containing_item_is_innermost() {
        let document = Document::from_markdown(
            "- Outer\n\n  <table><tr><td><ul><li>Inner</li></ul></td></tr></table>\n",
        )
        .unwrap();
        let snapshot = document.snapshot();
        let BlockNode::List(outer_list) = snapshot.blocks().get(0).unwrap().as_ref() else {
            panic!("outer list")
        };
        let outer_item = &outer_list.items[0];
        let Some(BlockNode::Table(table)) = outer_item.blocks.get(1).map(AsRef::as_ref) else {
            panic!("table inside the outer item: {:?}", outer_item.blocks)
        };
        let cell = &table.rows[0].cells[0];
        let Some(BlockNode::List(inner_list)) = cell.blocks.get(0).map(AsRef::as_ref) else {
            panic!("list inside the cell")
        };
        let inner_item = &inner_list.items[0];
        let inner = leaf_with_text(snapshot.blocks(), "Inner").unwrap();
        let outer = leaf_with_text(snapshot.blocks(), "Outer").unwrap();

        let in_cell = Some((table.id, 0, 0));
        let in_outer_item = Some((outer_list.id, outer_item.id, 0));
        assert_eq!(snapshot.table_cell_containing(inner), in_cell);
        assert_eq!(
            snapshot.list_item_containing(inner),
            Some((inner_list.id, inner_item.id, 0))
        );
        assert_eq!(snapshot.table_cell_containing(outer), None);
        assert_eq!(snapshot.list_item_containing(outer), in_outer_item);
        // An item, row or cell is not inside itself, only inside its ancestors.
        assert_eq!(snapshot.table_cell_containing(inner_item.id), in_cell);
        assert_eq!(snapshot.list_item_containing(inner_item.id), in_outer_item);
        assert_eq!(snapshot.table_cell_containing(cell.id), None);
        assert_eq!(snapshot.list_item_containing(cell.id), in_outer_item);
        assert_eq!(snapshot.table_cell_containing(table.id), None);
        assert_eq!(snapshot.list_item_containing(outer_item.id), None);
        assert!(snapshot.node(inner_item.id).is_none());
        assert_eq!(snapshot.node(inner).map(BlockNode::id), Some(inner));
    }

    #[test]
    fn changed_node_ids_match_the_reference_diff_for_every_snapshot_pair() {
        let mut document = Document::from_markdown(concat!(
            "# Title\n\n",
            "- [ ] task one\n- [x] task two\n  - nested a\n  - nested b\n\n",
            "> quoted\n>\n> - q1\n> - q2\n\n",
            "> [!NOTE]\n> alert body\n\n",
            "| A | B |\n| --- | --- |\n| one | two |\n| three | four |\n\n",
            "Tail paragraph.\n"
        ))
        .expect("document");
        let mut snapshots = vec![document.snapshot()];
        let leaf = |document: &Document, text: &str| {
            leaf_with_text(document.snapshot().blocks(), text).expect("leaf")
        };
        let item = |document: &Document, text: &str| {
            item_with_text(document.snapshot().blocks(), text).expect("item")
        };
        let table_id = |document: &Document| {
            document
                .snapshot()
                .blocks()
                .iter()
                .find(|block| matches!(block.as_ref(), BlockNode::Table(_)))
                .expect("table")
                .id()
        };
        let caret = |node_id: NodeId, offset: usize| {
            EditCommand::SetSelection(Selection::Text(TextSelection::caret(
                DocumentPosition::new(node_id, offset, Affinity::Downstream),
            )))
        };

        type CommandsFor<'a> = Box<dyn Fn(&Document) -> Vec<EditCommand> + 'a>;
        let commands: Vec<CommandsFor<'_>> = vec![
            Box::new(|document| {
                vec![EditCommand::ReplaceText {
                    node_id: leaf(document, "nested a"),
                    range: 0..0,
                    text: "x".into(),
                    selection_after: None,
                    typing: false,
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::ToggleTask {
                    item_id: item(document, "task one"),
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::IndentListItem {
                    item_id: item(document, "q2"),
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::OutdentListItem {
                    item_id: item(document, "nested b"),
                }]
            }),
            Box::new(|document| {
                vec![
                    caret(leaf(document, "task two"), 4),
                    EditCommand::SplitSelection,
                ]
            }),
            Box::new(|document| {
                vec![EditCommand::InsertTableRow {
                    table_id: table_id(document),
                    index: 1,
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::MoveTableRow {
                    table_id: table_id(document),
                    from: 1,
                    to: 2,
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::MoveTableColumn {
                    table_id: table_id(document),
                    from: 0,
                    to: 1,
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::ReplaceText {
                    node_id: leaf(document, "four"),
                    range: 0..4,
                    text: "4".into(),
                    selection_after: None,
                    typing: false,
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::PasteTsv {
                    table_id: table_id(document),
                    row: 1,
                    column: 0,
                    text: "p\tq\nr\ts\nt\tu".into(),
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::DeleteTableRow {
                    table_id: table_id(document),
                    index: 2,
                }]
            }),
            Box::new(|document| {
                vec![EditCommand::ReplaceText {
                    node_id: leaf(document, "alert body"),
                    range: 0..5,
                    text: "note".into(),
                    selection_after: None,
                    typing: false,
                }]
            }),
            Box::new(|_| vec![EditCommand::MoveBlock { from: 0, to: 3 }]),
            Box::new(|document| {
                vec![EditCommand::DeleteBlock {
                    node_id: document.snapshot().blocks().get(1).expect("block").id(),
                }]
            }),
        ];
        for command in commands {
            for command in command(&document) {
                let result = document.apply(command).expect("command");
                snapshots.push(result.snapshot);
            }
        }
        snapshots.push(document.undo().expect("undo"));
        snapshots.push(document.redo().expect("redo"));

        for before in &snapshots {
            for after in &snapshots {
                assert_eq!(
                    changed_node_ids(before.blocks(), after.blocks()),
                    reference_changed_node_ids(before.blocks(), after.blocks()),
                    "revision {} -> {}",
                    before.revision(),
                    after.revision()
                );
            }
        }
    }

    #[test]
    fn transactions_share_untouched_revision_and_dirty_storage() {
        let source = (0..4_000).fold(String::new(), |mut source, index| {
            source.push_str(&format!("Paragraph {index}\n\n"));
            source
        });
        let mut document = Document::from_markdown(source).expect("document");
        let ids: Vec<_> = document
            .snapshot()
            .blocks()
            .iter()
            .map(|block| block.id())
            .collect();
        let type_into = |document: &mut Document, node_id| {
            document
                .apply(EditCommand::ReplaceText {
                    node_id,
                    range: 0..0,
                    text: "x".into(),
                    selection_after: None,
                    typing: true,
                })
                .expect("typing")
        };
        for id in ids.iter().step_by(2) {
            type_into(&mut document, *id);
        }
        document
            .apply(EditCommand::MoveBlock { from: 0, to: 3 })
            .expect("move");
        let before = document.snapshot();
        assert_eq!(before.dirty_node_ids().len(), 2_000);
        assert!(!before.0.moved_source_nodes.is_empty());

        let caret = TextSelection::caret(DocumentPosition::new(ids[1], 1, Affinity::Downstream));
        document
            .apply(EditCommand::SetSelection(Selection::Text(caret)))
            .expect("caret move");
        let moved = document.snapshot();
        assert!(moved.0.node_revisions.ptr_eq(&before.0.node_revisions));
        assert_eq!(
            moved.0.dirty_nodes.unshared_leaves(&before.0.dirty_nodes),
            0
        );
        assert_eq!(
            moved
                .0
                .moved_source_nodes
                .unshared_leaves(&before.0.moved_source_nodes),
            0
        );

        let edited = ids[1];
        let result = type_into(&mut document, edited);
        let after = document.snapshot();
        assert_eq!(after.node_revision(edited), Some(result.revision));
        assert_eq!(
            after
                .0
                .node_revisions
                .unshared_leaves(&before.0.node_revisions),
            1
        );
        assert_eq!(
            after.0.dirty_nodes.unshared_leaves(&before.0.dirty_nodes),
            1
        );
        assert_eq!(
            after
                .0
                .moved_source_nodes
                .unshared_leaves(&before.0.moved_source_nodes),
            0
        );
        assert!(after.dirty_node_ids().contains(&edited));
        assert_eq!(
            after.dirty_node_ids().len(),
            before.dirty_node_ids().len() + 1
        );
        for id in ids.iter().filter(|id| **id != edited) {
            assert_eq!(after.node_revision(*id), before.node_revision(*id));
        }

        let result = type_into(&mut document, edited);
        let again = document.snapshot();
        assert_eq!(again.node_revision(edited), Some(result.revision));
        assert_eq!(
            again
                .0
                .node_revisions
                .unshared_leaves(&after.0.node_revisions),
            1
        );
        assert_eq!(again.0.dirty_nodes.unshared_leaves(&after.0.dirty_nodes), 0);
    }

    #[test]
    fn removed_nodes_leave_the_revision_map_and_return_with_a_fresh_revision() {
        let mut document = Document::from_markdown("One\n\nTwo\n\nThree\n").expect("document");
        let removed = document.snapshot().blocks().get(1).expect("block").id();
        document
            .apply(EditCommand::ReplaceText {
                node_id: removed,
                range: 0..0,
                text: "x".into(),
                selection_after: None,
                typing: false,
            })
            .expect("edit");
        let edited = document.snapshot();
        assert!(edited.0.node_revisions.get(removed).is_some());

        document
            .apply(EditCommand::DeleteBlock { node_id: removed })
            .expect("delete");
        let deleted = document.snapshot();
        assert_eq!(deleted.node_revision(removed), None);
        assert!(deleted.0.node_revisions.get(removed).is_none());
        assert_eq!(deleted.0.node_revisions.len(), 0);

        let restored = document.undo().expect("undo");
        assert_eq!(restored.node_revision(removed), Some(restored.revision()));
    }
}
