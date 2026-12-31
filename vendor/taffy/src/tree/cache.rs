//! A cache for storing the results of layout computation
use crate::geometry::{Line, Size};
use crate::style::AvailableSpace;
use crate::tree::{LayoutInput, LayoutOutput, RequestedAxis, RunMode, SizingMode};

/// The number of cache entries for each node in the tree
const CACHE_SIZE: usize = 9;

/// Cached intermediate layout results
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub(crate) struct CacheEntry<T> {
    /// The initial cached size of the node itself
    known_dimensions: Size<Option<f32>>,
    /// The initial cached size of the parent's node
    available_space: Size<AvailableSpace>,
    /// The cached size and baselines of the item
    content: T,
}

/// Where a grid item has its first baseline when it is laid out at its minimum
/// width. A grid that aligns its items by their baselines asks for this in
/// every pass.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct ItemBaseline {
    /// The size percentages of the item refer to. `None` if it has none.
    pub parent_size: Option<Size<Option<f32>>>,
    /// The first baseline
    pub baseline: Option<f32>,
    /// The height
    pub height: f32,
}

/// A cached measurement. A request for the width alone can leave the height
/// open. It is NaN then, and the rest of the request is kept to finish it.
/// Nodes keep up to nine of these, so the fields are packed.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
struct MeasureEntry {
    /// The initial cached size of the node itself. NaN stands for `None`.
    known_dimensions: Size<f32>,
    /// The definite part of the available space. The kind is in `flags`.
    available_space: Size<f32>,
    /// The cached size of the item
    size: Size<f32>,
    /// The size percentages refer to. NaN stands for `None`.
    parent_size: Size<f32>,
    /// Whether the size styles of the item were ignored. A `bool` also leaves
    /// room for the tag of an `Option` around the entry.
    content_sizing: bool,
    /// Two bits for each available space, then the switches below
    flags: u8,
}

/// The top margin of the item could collapse
const COLLAPSIBLE_START: u8 = 1 << 4;
/// The bottom margin of the item could collapse
const COLLAPSIBLE_END: u8 = 1 << 5;

#[inline(always)]
fn pack_space(space: AvailableSpace) -> (f32, u8) {
    match space {
        AvailableSpace::Definite(value) => (value, 0),
        AvailableSpace::MinContent => (0., 1),
        AvailableSpace::MaxContent => (0., 2),
    }
}

#[inline(always)]
fn unpack_space(value: f32, kind: u8) -> AvailableSpace {
    match kind & 3 {
        0 => AvailableSpace::Definite(value),
        1 => AvailableSpace::MinContent,
        _ => AvailableSpace::MaxContent,
    }
}

impl MeasureEntry {
    #[inline]
    fn new(inputs: &LayoutInput, size: Size<f32>) -> Self {
        let (width, width_kind) = pack_space(inputs.available_space.width);
        let (height, height_kind) = pack_space(inputs.available_space.height);
        let mut flags = width_kind | height_kind << 2;
        if inputs.vertical_margins_are_collapsible.start {
            flags |= COLLAPSIBLE_START;
        }
        if inputs.vertical_margins_are_collapsible.end {
            flags |= COLLAPSIBLE_END;
        }
        Self {
            known_dimensions: inputs.known_dimensions.map(|v| v.unwrap_or(f32::NAN)),
            available_space: Size { width, height },
            size,
            parent_size: inputs.parent_size.map(|v| v.unwrap_or(f32::NAN)),
            content_sizing: inputs.sizing_mode == SizingMode::ContentSize,
            flags,
        }
    }

    #[inline(always)]
    fn known_dimensions(&self) -> Size<Option<f32>> {
        self.known_dimensions.map(|v| (!v.is_nan()).then_some(v))
    }

    #[inline(always)]
    fn available_space(&self) -> Size<AvailableSpace> {
        Size {
            width: unpack_space(self.available_space.width, self.flags),
            height: unpack_space(self.available_space.height, self.flags >> 2),
        }
    }

    /// The original request, for both axes
    fn request(&self) -> LayoutInput {
        LayoutInput {
            run_mode: RunMode::ComputeSize,
            sizing_mode: if self.content_sizing { SizingMode::ContentSize } else { SizingMode::InherentSize },
            axis: RequestedAxis::Both,
            known_dimensions: self.known_dimensions(),
            parent_size: self.parent_size.map(|v| (!v.is_nan()).then_some(v)),
            available_space: self.available_space(),
            vertical_margins_are_collapsible: Line {
                start: self.flags & COLLAPSIBLE_START != 0,
                end: self.flags & COLLAPSIBLE_END != 0,
            },
        }
    }
}

/// The answer of a cache to a layout request
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CacheLookup {
    /// The stored result
    Hit(LayoutOutput),
    /// The height of an earlier measurement is still open and decides this
    /// request. Compute the enclosed request, store it with the enclosed
    /// width, which was handed out already, then ask again.
    Finish(LayoutInput, f32),
    /// Nothing usable is stored
    Miss,
}

/// A cache for caching the results of a sizing a Grid Item or Flexbox Item
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Cache {
    /// The cache entry for the node's final layout
    final_layout_entry: Option<CacheEntry<LayoutOutput>>,
    /// The cache entries for the node's preliminary size measurements
    #[cfg(all(feature = "std", not(feature = "serde")))]
    measure_entries: Option<Box<[Option<MeasureEntry>; CACHE_SIZE]>>,
    #[cfg(any(not(feature = "std"), feature = "serde"))]
    measure_entries: [Option<MeasureEntry>; CACHE_SIZE],
    /// The baseline of the node as a grid item
    #[cfg(all(feature = "std", not(feature = "serde")))]
    item_baseline: Option<Box<ItemBaseline>>,
    #[cfg(any(not(feature = "std"), feature = "serde"))]
    item_baseline: Option<ItemBaseline>,
    /// Tracks if all cache entries are empty
    is_empty: bool,
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Cache {
    /// Create a new empty cache
    pub const fn new() -> Self {
        Self {
            final_layout_entry: None,
            #[cfg(all(feature = "std", not(feature = "serde")))]
            measure_entries: None,
            #[cfg(any(not(feature = "std"), feature = "serde"))]
            measure_entries: [None; CACHE_SIZE],
            item_baseline: None,
            is_empty: true,
        }
    }

    /// Return the cache slot to cache the current computed result in
    ///
    /// ## Caching Strategy
    ///
    /// We need multiple cache slots, because a node's size is often queried by it's parent multiple times in the course of the layout
    /// process, and we don't want later results to clobber earlier ones.
    ///
    /// The two variables that we care about when determining cache slot are:
    ///
    ///   - How many "known_dimensions" are set. In the worst case, a node may be called first with neither dimension known, then with one
    ///     dimension known (either width of height - which doesn't matter for our purposes here), and then with both dimensions known.
    ///   - Whether unknown dimensions are being sized under a min-content or a max-content available space constraint (definite available space
    ///     shares a cache slot with max-content because a node will generally be sized under one or the other but not both).
    ///
    /// ## Cache slots:
    ///
    /// - Slot 0: Both known_dimensions were set
    /// - Slots 1-4: 1 of 2 known_dimensions were set and:
    ///   - Slot 1: width but not height known_dimension was set and the other dimension was either a MaxContent or Definite available space constraintraint
    ///   - Slot 2: width but not height known_dimension was set and the other dimension was a MinContent constraint
    ///   - Slot 3: height but not width known_dimension was set and the other dimension was either a MaxContent or Definite available space constraintable space constraint
    ///   - Slot 4: height but not width known_dimension was set and the other dimension was a MinContent constraint
    /// - Slots 5-8: Neither known_dimensions were set and:
    ///   - Slot 5: x-axis available space is MaxContent or Definite and y-axis available space is MaxContent or Definite
    ///   - Slot 6: x-axis available space is MaxContent or Definite and y-axis available space is MinContent
    ///   - Slot 7: x-axis available space is MinContent and y-axis available space is MaxContent or Definite
    ///   - Slot 8: x-axis available space is MinContent and y-axis available space is MinContent
    #[inline]
    fn compute_cache_slot(known_dimensions: Size<Option<f32>>, available_space: Size<AvailableSpace>) -> usize {
        use AvailableSpace::{Definite, MaxContent, MinContent};

        let has_known_width = known_dimensions.width.is_some();
        let has_known_height = known_dimensions.height.is_some();

        // Slot 0: Both known_dimensions were set
        if has_known_width && has_known_height {
            return 0;
        }

        // Slot 1: width but not height known_dimension was set and the other dimension was either a MaxContent or Definite available space constraint
        // Slot 2: width but not height known_dimension was set and the other dimension was a MinContent constraint
        if has_known_width && !has_known_height {
            return 1 + (available_space.height == MinContent) as usize;
        }

        // Slot 3: height but not width known_dimension was set and the other dimension was either a MaxContent or Definite available space constraint
        // Slot 4: height but not width known_dimension was set and the other dimension was a MinContent constraint
        if has_known_height && !has_known_width {
            return 3 + (available_space.width == MinContent) as usize;
        }

        // Slots 5-8: Neither known_dimensions were set and:
        match (available_space.width, available_space.height) {
            // Slot 5: x-axis available space is MaxContent or Definite and y-axis available space is MaxContent or Definite
            (MaxContent | Definite(_), MaxContent | Definite(_)) => 5,
            // Slot 6: x-axis available space is MaxContent or Definite and y-axis available space is MinContent
            (MaxContent | Definite(_), MinContent) => 6,
            // Slot 7: x-axis available space is MinContent and y-axis available space is MaxContent or Definite
            (MinContent, MaxContent | Definite(_)) => 7,
            // Slot 8: x-axis available space is MinContent and y-axis available space is MinContent
            (MinContent, MinContent) => 8,
        }
    }

    /// Try to retrieve a cached result from the cache
    #[inline]
    pub fn get(
        &self,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: RunMode,
    ) -> Option<LayoutOutput> {
        match run_mode {
            RunMode::PerformLayout => self
                .final_layout_entry
                .filter(|entry| {
                    let cached_size = entry.content.size;
                    (known_dimensions.width == entry.known_dimensions.width
                        || known_dimensions.width == Some(cached_size.width))
                        && (known_dimensions.height == entry.known_dimensions.height
                            || known_dimensions.height == Some(cached_size.height))
                        && (known_dimensions.width.is_some()
                            || entry.available_space.width.is_roughly_equal(available_space.width))
                        && (known_dimensions.height.is_some()
                            || entry.available_space.height.is_roughly_equal(available_space.height))
                })
                .map(|e| e.content),
            RunMode::ComputeSize => {
                let request = LayoutInput {
                    run_mode,
                    sizing_mode: SizingMode::InherentSize,
                    axis: RequestedAxis::Both,
                    known_dimensions,
                    parent_size: Size::NONE,
                    available_space,
                    vertical_margins_are_collapsible: Line::FALSE,
                };
                match self.lookup(&request) {
                    CacheLookup::Hit(output) => Some(output),
                    _ => None,
                }
            }
            RunMode::PerformHiddenLayout => None,
        }
    }

    /// Look up the result of any request, including one for a single axis
    #[inline]
    pub fn lookup(&self, inputs: &LayoutInput) -> CacheLookup {
        let LayoutInput { known_dimensions, available_space, run_mode, .. } = *inputs;
        if run_mode != RunMode::ComputeSize {
            return self.get(known_dimensions, available_space, run_mode).map_or(CacheLookup::Miss, CacheLookup::Hit);
        }
        // Text and final-layout-only nodes need no measurement array.
        #[cfg(all(feature = "std", not(feature = "serde")))]
        let Some(entries) = self.measure_entries.as_deref() else { return CacheLookup::Miss };
        #[cfg(any(not(feature = "std"), feature = "serde"))]
        let entries = &self.measure_entries;
        for entry in entries.iter().flatten() {
            let (size, known, space) = (entry.size, entry.known_dimensions(), entry.available_space());
            if !((known_dimensions.width == known.width
                || known_dimensions.width == Some(size.width))
                && (known_dimensions.width.is_some()
                    || space.width.is_roughly_equal(available_space.width))
                && (known_dimensions.height.is_some()
                    || space.height.is_roughly_equal(available_space.height)))
            {
                continue;
            }
            if known_dimensions.height != known.height {
                // A previously automatic height matching the new
                // definite height does not establish intrinsic-width
                // equivalence. Descendants may now stretch.
                let comparable = known_dimensions.height.is_some()
                    && (known_dimensions.width.is_some()
                        || available_space.width.is_definite()
                        || known.height.is_some());
                if !comparable {
                    continue;
                }
                if size.height.is_nan() {
                    return CacheLookup::Finish(entry.request(), size.width);
                }
                if known_dimensions.height != Some(size.height) {
                    continue;
                }
            } else if size.height.is_nan() && !inputs.width_only() {
                return CacheLookup::Finish(entry.request(), size.width);
            }
            return CacheLookup::Hit(LayoutOutput::from_outer_size(size));
        }
        CacheLookup::Miss
    }

    /// Store the result of a request
    pub fn store_request(&mut self, inputs: &LayoutInput, output: LayoutOutput) {
        let LayoutInput { known_dimensions, available_space, run_mode, .. } = *inputs;
        if run_mode != RunMode::ComputeSize {
            return self.store(known_dimensions, available_space, run_mode, output);
        }
        self.is_empty = false;
        let cache_slot = Self::compute_cache_slot(known_dimensions, available_space);
        #[cfg(all(feature = "std", not(feature = "serde")))]
        let entries = self.measure_entries.get_or_insert_with(|| Box::new([None; CACHE_SIZE]));
        #[cfg(any(not(feature = "std"), feature = "serde"))]
        let entries = &mut self.measure_entries;
        entries[cache_slot] = Some(MeasureEntry::new(inputs, output.size));
    }

    /// Store a computed size in the cache
    pub fn store(
        &mut self,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: RunMode,
        layout_output: LayoutOutput,
    ) {
        match run_mode {
            RunMode::PerformLayout => {
                self.is_empty = false;
                self.final_layout_entry = Some(CacheEntry { known_dimensions, available_space, content: layout_output })
            }
            RunMode::ComputeSize => self.store_request(
                &LayoutInput {
                    run_mode,
                    sizing_mode: SizingMode::InherentSize,
                    axis: RequestedAxis::Both,
                    known_dimensions,
                    parent_size: Size::NONE,
                    available_space,
                    vertical_margins_are_collapsible: Line::FALSE,
                },
                layout_output,
            ),
            RunMode::PerformHiddenLayout => {}
        }
    }

    /// The stored baseline of a grid item, if it holds for this parent size.
    /// The final layout goes: measuring a block places its contents, so they
    /// may have changed since.
    #[inline]
    pub fn item_baseline(&mut self, parent_size: Size<Option<f32>>) -> Option<ItemBaseline> {
        self.final_layout_entry = None;
        #[cfg(all(feature = "std", not(feature = "serde")))]
        let stored = self.item_baseline.as_deref().copied();
        #[cfg(any(not(feature = "std"), feature = "serde"))]
        let stored = self.item_baseline;
        stored.filter(|item| item.parent_size.is_none_or(|size| size == parent_size))
    }

    /// Store the baseline of a grid item. The layout it was taken from is not
    /// the final one. At its minimum width a text breaks at every opportunity.
    /// At the same width, but given, it fills its lines.
    pub fn store_item_baseline(&mut self, item: ItemBaseline) {
        self.is_empty = false;
        self.final_layout_entry = None;
        #[cfg(all(feature = "std", not(feature = "serde")))]
        let item = Box::new(item);
        self.item_baseline = Some(item);
    }

    /// Clear all cache entries and reports clear operation outcome ([`ClearState`])
    pub fn clear(&mut self) -> ClearState {
        if self.is_empty {
            return ClearState::AlreadyEmpty;
        }
        *self = Self::new();
        ClearState::Cleared
    }

    /// Returns true if all cache entries are None, else false
    pub fn is_empty(&self) -> bool {
        self.is_empty
    }
}

/// Clear operation outcome. See [`Cache::clear`]
pub enum ClearState {
    /// Cleared some values
    Cleared,
    /// Everything was already cleared
    AlreadyEmpty,
}

const _: () = assert!(core::mem::size_of::<Option<MeasureEntry>>() == 36);
