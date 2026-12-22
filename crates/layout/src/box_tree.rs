use crate::geom::{Rect, Point, Size, Transform};
use crate::writing_mode::{SizeFlow, WritingMode};

#[derive(Debug, Clone)]
pub struct BoxTree {
    pub root: BoxNodeId,
    pub nodes: Vec<BoxNode>,
    pub dirty: bool,
}

impl BoxTree {
    pub fn new() -> Self {
        let root = BoxNodeId(0);
        let mut nodes = Vec::new();
        nodes.push(BoxNode::new_root(root));
        Self { root, nodes, dirty: false }
    }

    /// Reserve capacity for `additional` boxes so the flat node arena grows in
    /// one shot instead of reallocating as boxes are pushed.
    pub fn reserve(&mut self, additional: usize) {
        self.nodes.reserve(additional);
    }

    pub fn create_node(&mut self, parent: BoxNodeId, box_type: BoxType, style: BoxStyle) -> BoxNodeId {
        let id = BoxNodeId(self.nodes.len());
        let node = BoxNode::new(id, parent, box_type, style);
        // Link into the parent's child list, appending so document order is
        // preserved. Children live in a first-child/next-sibling linked list
        // (CSR-style flat indices) rather than a per-box `Vec`.
        match self.nodes[parent.0].last_child {
            Some(last) => self.nodes[last.0].next_sibling = Some(id),
            None => self.nodes[parent.0].first_child = Some(id),
        }
        self.nodes[parent.0].last_child = Some(id);
        self.nodes.push(node);
        self.dirty = true;
        id
    }

    pub fn get(&self, id: BoxNodeId) -> Option<&BoxNode> {
        self.nodes.get(id.0)
    }

    pub fn get_mut(&mut self, id: BoxNodeId) -> Option<&mut BoxNode> {
        self.nodes.get_mut(id.0)
    }

    /// Iterate the box's children in document order. Allocation-free: children
    /// are stored as a first-child/next-sibling linked list over the flat node
    /// arena, not as a per-box `Vec`.
    pub fn children(&self, id: BoxNodeId) -> ChildIter<'_> {
        ChildIter { next: self.nodes[id.0].first_child, nodes: &self.nodes }
    }

    /// Collect the box's child IDs in document order into a fresh `Vec`.
    pub fn child_ids(&self, id: BoxNodeId) -> Vec<BoxNodeId> {
        self.children(id).collect()
    }

    pub fn remove(&mut self, id: BoxNodeId) {
        if let Some(node) = self.nodes.get_mut(id.0) {
            node.removed = true;
        }
        self.dirty = true;
    }

    pub fn layout(&mut self, viewport: Size) {
        if !self.dirty {
            return;
        }
        self.layout_node(self.root, viewport);
        self.dirty = false;
    }

    fn layout_node(&mut self, id: BoxNodeId, viewport: Size) {
        let node = self.nodes[id.0].clone();
        match node.box_type {
            BoxType::Block => self.layout_block(id, viewport),
            BoxType::Inline => self.layout_inline(id, viewport),
            BoxType::Flex => self.layout_flex(id, viewport),
            BoxType::Grid => self.layout_grid(id, viewport),
            BoxType::Table => self.layout_table(id, viewport),
            BoxType::Text => self.layout_text(id, viewport),
            BoxType::Replaced => self.layout_replaced(id, viewport),
            _ => {}
        }
    }

    fn layout_block(&mut self, id: BoxNodeId, viewport: Size) {
        let mut node = self.nodes[id.0].clone();
        let wm = node.style.writing_mode;
        let containing_block = self.get_containing_block(id);
        let cb_size = containing_block.map(|cb| cb.layout_box.size).unwrap_or(viewport);
        // The containing block's extents on this box's **inline** and **block**
        // axes (css-writing-modes-4 §7.2: the rules that apply to the
        // horizontal dimension in horizontal writing modes apply to the
        // inline dimension here). With `horizontal-tb` these are the
        // containing block's width and height, as before.
        let cb_inline = cb_size.inline_size(wm);
        let cb_block = cb_size.block_size(wm);

        node.layout_box.size.width = self.compute_width(&node, cb_inline);
        node.layout_box.size.height = self.compute_height(&node, cb_block);
        node.layout_box.origin = self.compute_position(&node, containing_block, wm);
        node.layout_box.update_rects();

        // Children stack along the **block** axis from the content box's
        // block-start edge, inset by the padding and border on the **inline**
        // axis. On a reversed block flow (`vertical-rl`, `sideways-rl`) the
        // block-start edge is the far side of the content box.
        let inline_horizontal = wm.inline_axis().is_horizontal();
        let content_inline = if inline_horizontal {
            node.layout_box.origin.x + node.layout_box.padding.left + node.layout_box.border.left
        } else {
            node.layout_box.origin.y + node.layout_box.padding.top + node.layout_box.border.top
        };
        let content_block_start = if inline_horizontal {
            // `horizontal-tb`: the block axis is the y axis and always flows
            // top-to-bottom.
            node.layout_box.origin.y + node.layout_box.padding.top + node.layout_box.border.top
        } else if wm.block_flows_forward() {
            node.layout_box.origin.x + node.layout_box.padding.left + node.layout_box.border.left
        } else {
            node.layout_box.origin.x + node.layout_box.size.width
                - node.layout_box.padding.right
                - node.layout_box.border.right
        };
        let mut block_cursor = content_block_start;

        let mut child_id = node.first_child;
        while let Some(id) = child_id {
            let mut child = self.nodes[id.0].clone();
            child_id = child.next_sibling;
            if matches!(child.box_type, BoxType::Block | BoxType::Flex | BoxType::Grid | BoxType::Table) {
                child.layout_box.origin = if inline_horizontal {
                    Point::new(content_inline, block_cursor)
                } else {
                    Point::new(block_cursor, content_inline)
                };
                self.layout_node(id, viewport);
                let child_wm = self.nodes[id.0].style.writing_mode;
                block_cursor += self.nodes[id.0].layout_box.size.block_size(child_wm)
                    + self.nodes[id.0].layout_box.margin.block_start(child_wm)
                    + self.nodes[id.0].layout_box.margin.block_end(child_wm);
            }
        }

        self.nodes[id.0] = node;
    }

    fn layout_inline(&mut self, _id: BoxNodeId, _viewport: Size) {
    }

    fn layout_flex(&mut self, _id: BoxNodeId, _viewport: Size) {
    }

    fn layout_grid(&mut self, _id: BoxNodeId, _viewport: Size) {
    }

    fn layout_table(&mut self, _id: BoxNodeId, _viewport: Size) {
    }

    fn layout_text(&mut self, _id: BoxNodeId, _viewport: Size) {
    }

    fn layout_replaced(&mut self, _id: BoxNodeId, _viewport: Size) {
    }

    /// The used inline size: `Width` resolved against the containing block's
    /// **inline** extent (`width` in horizontal writing modes, `height` in
    /// vertical ones).
    fn compute_width(&self, node: &BoxNode, containing_inline: f32) -> f32 {
        match node.style.width {
            Width::Auto => containing_inline - node.style.margin.left - node.style.margin.right - node.style.padding.left - node.style.padding.right - node.style.border.left - node.style.border.right,
            Width::Length(l) => l,
            Width::Percentage(p) => containing_inline * p / 100.0,
        }
    }

    /// The used block size: `Height` resolved against the containing block's
    /// **block** extent.
    fn compute_height(&self, node: &BoxNode, containing_block: f32) -> f32 {
        match node.style.height {
            Height::Auto => 0.0,
            Height::Length(l) => l,
            Height::Percentage(p) => containing_block * p / 100.0,
        }
    }

    /// The box's border-box origin: the containing block's content-box origin
    /// plus the box's own start-side margin, mapped through `wm` (W158A).
    ///
    /// With `horizontal-tb` this is the pre-W158A formula term for term.
    fn compute_position(&self, node: &BoxNode, containing_block: Option<&BoxNode>, wm: WritingMode) -> Point {
        let cb = containing_block.unwrap_or_else(|| &self.nodes[0]);
        // The containing block's content-box edges on each physical axis.
        let content_x = cb.layout_box.origin.x + cb.layout_box.padding.left + cb.layout_box.border.left;
        let content_y = cb.layout_box.origin.y + cb.layout_box.padding.top + cb.layout_box.border.top;
        // This box's start-side margins on each physical axis.
        let (margin_x, margin_y) = (node.style.margin.left, node.style.margin.top);
        if wm.inline_axis().is_horizontal() {
            Point::new(content_x + margin_x, content_y + margin_y)
        } else {
            // The inline axis is the physical y axis: `margin-inline-start`
            // (stored in `margin.top` for a vertical mode) offsets on y, and
            // `margin-block-start` (`margin.left`) on x.
            Point::new(content_x + margin_y, content_y + margin_x)
        }
    }

    fn get_containing_block(&self, id: BoxNodeId) -> Option<&BoxNode> {
        let node = &self.nodes[id.0];
        if node.parent.0 == 0 && id.0 == 0 {
            None
        } else {
            self.nodes.get(node.parent.0)
        }
    }
}

/// Iterator over the child IDs of a box, in document order.
pub struct ChildIter<'a> {
    next: Option<BoxNodeId>,
    nodes: &'a Vec<BoxNode>,
}

impl<'a> Iterator for ChildIter<'a> {
    type Item = BoxNodeId;
    fn next(&mut self) -> Option<Self::Item> {
        let cur = self.next?;
        self.next = self.nodes[cur.0].next_sibling;
        Some(cur)
    }
}

impl Default for BoxTree {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct BoxNodeId(pub usize);

#[derive(Debug, Clone)]
pub struct BoxNode {
    pub id: BoxNodeId,
    pub parent: BoxNodeId,
    /// First child index, or `None` for a leaf. Children are linked through
    /// `next_sibling` (first-child / next-sibling CSR representation) instead
    /// of a per-box `Vec<BoxNodeId>`.
    pub first_child: Option<BoxNodeId>,
    /// Next sibling index, or `None` for the last child.
    pub next_sibling: Option<BoxNodeId>,
    /// Last child index, or `None` for a leaf — keeps `create_node` append O(1)
    /// and preserves document order.
    pub last_child: Option<BoxNodeId>,
    pub box_type: BoxType,
    pub style: BoxStyle,
    pub layout_box: BoxLayoutBox,
    pub removed: bool,
    pub dom_node: Option<u32>,
}

impl BoxNode {
    fn new(id: BoxNodeId, parent: BoxNodeId, box_type: BoxType, style: BoxStyle) -> Self {
        Self {
            id,
            parent,
            first_child: None,
            next_sibling: None,
            last_child: None,
            box_type,
            style,
            layout_box: BoxLayoutBox::new(),
            removed: false,
            dom_node: None,
        }
    }

    fn new_root(id: BoxNodeId) -> Self {
        Self {
            id,
            parent: BoxNodeId(usize::MAX),
            first_child: None,
            next_sibling: None,
            last_child: None,
            box_type: BoxType::Block,
            style: BoxStyle::default(),
            layout_box: BoxLayoutBox::new(),
            removed: false,
            dom_node: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BoxType {
    Block,
    Inline,
    Flex,
    Grid,
    Table,
    TableRow,
    TableCell,
    TableCaption,
    Text,
    Replaced,
    Anonymous,
}

#[derive(Debug, Clone)]
pub struct BoxStyle {
    pub display: DisplayType,
    pub position: Position,
    pub width: Width,
    pub height: Height,
    pub min_width: Width,
    pub max_width: Width,
    pub min_height: Height,
    pub max_height: Height,
    pub margin: BoxEdges,
    pub padding: BoxEdges,
    pub border: BoxEdges,
    pub border_radius: BorderRadius,
    pub background: Background,
    pub color: Color,
    pub font: FontStyle,
    pub text_align: TextAlign,
    pub vertical_align: VerticalAlign,
    pub white_space: WhiteSpace,
    pub direction: Direction,
    /// The box's effective writing mode (W158A). `horizontal-tb` — the
    /// initial value — keeps every pre-W158A golden byte-identical, because
    /// the flow-relative mapping is the identity in that mode.
    pub writing_mode: WritingMode,
    pub overflow: Overflow,
    pub z_index: i32,
    pub opacity: f32,
    pub transform: Option<Transform>,
    pub filter: Option<String>,
    pub perspective: Option<f32>,
    pub flex: FlexStyle,
    pub grid: GridStyle,
    pub float_left: bool,
    pub float_right: bool,
    pub clear: Clear,
    pub grid_column_start: GridLine,
    pub grid_column_end: GridLine,
    pub grid_row_start: GridLine,
    pub grid_row_end: GridLine,
    pub top: Width,
    pub right: Width,
    pub bottom: Width,
    pub left: Width,
    pub layer_id: Option<u32>,
}

impl Default for BoxStyle {
    fn default() -> Self {
        Self {
            display: DisplayType::Block,
            position: Position::Static,
            width: Width::Auto,
            height: Height::Auto,
            min_width: Width::Auto,
            max_width: Width::Auto,
            min_height: Height::Auto,
            max_height: Height::Auto,
            margin: BoxEdges::default(),
            padding: BoxEdges::default(),
            border: BoxEdges::default(),
            border_radius: BorderRadius::default(),
            background: Background::default(),
            color: Color::black(),
            font: FontStyle::default(),
            text_align: TextAlign::Start,
            vertical_align: VerticalAlign::Baseline,
            white_space: WhiteSpace::Normal,
            direction: Direction::Ltr,
            writing_mode: WritingMode::horizontal_tb(),
            overflow: Overflow::Visible,
            z_index: 0,
            opacity: 1.0,
            transform: None,
            filter: None,
            perspective: None,
            flex: FlexStyle::default(),
            grid: GridStyle::default(),
            float_left: false,
            float_right: false,
            clear: Clear::None,
            grid_column_start: GridLine::Auto,
            grid_column_end: GridLine::Auto,
            grid_row_start: GridLine::Auto,
            grid_row_end: GridLine::Auto,
            top: Width::Auto,
            right: Width::Auto,
            bottom: Width::Auto,
            left: Width::Auto,
            layer_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DisplayType {
    Block,
    Inline,
    InlineBlock,
    Flex,
    InlineFlex,
    Grid,
    InlineGrid,
    Table,
    InlineTable,
    TableRow,
    TableCell,
    TableCaption,
    None,
    Contents,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Width {
    #[default]
    Auto,
    Length(f32),
    Percentage(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Height {
    Auto,
    Length(f32),
    Percentage(f32),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BoxEdges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

/// Flow-relative accessors for [`BoxEdges`] — the box-tree twin of the
/// `crate::Edges` accessors in `writing_mode`. The mapping itself lives in
/// `writing_mode`; these just read the four physical slots through it.
impl BoxEdges {
    /// The edge on `wm`'s inline-start side.
    pub fn inline_start(self, wm: WritingMode) -> f32 {
        self.side(wm.inline_start())
    }

    /// The edge on `wm`'s inline-end side.
    pub fn inline_end(self, wm: WritingMode) -> f32 {
        self.side(wm.inline_end())
    }

    /// The edge on `wm`'s block-start side.
    pub fn block_start(self, wm: WritingMode) -> f32 {
        self.side(wm.block_start())
    }

    /// The edge on `wm`'s block-end side.
    pub fn block_end(self, wm: WritingMode) -> f32 {
        self.side(wm.block_end())
    }

    /// The edge on a physical side.
    pub fn side(self, side: crate::writing_mode::PhysicalSide) -> f32 {
        use crate::writing_mode::PhysicalSide;
        match side {
            PhysicalSide::Top => self.top,
            PhysicalSide::Right => self.right,
            PhysicalSide::Bottom => self.bottom,
            PhysicalSide::Left => self.left,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BorderRadius {
    pub top_left: f32,
    pub top_right: f32,
    pub bottom_right: f32,
    pub bottom_left: f32,
}

#[derive(Debug, Clone, Default)]
pub struct Background {
    pub color: Option<Color>,
    pub image: Option<String>,
    pub repeat: BackgroundRepeat,
    pub position: BackgroundPosition,
    pub size: BackgroundSize,
    pub attachment: BackgroundAttachment,
    pub origin: BackgroundOrigin,
    pub clip: BackgroundClip,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BackgroundRepeat {
    #[default]
    Repeat,
    RepeatX,
    RepeatY,
    NoRepeat,
    Space,
    Round,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BackgroundPosition {
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    CenterLeft,
    Center,
    CenterRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
    Custom(f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BackgroundSize {
    #[default]
    Auto,
    Cover,
    Contain,
    Length(f32, f32),
    Percentage(f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BackgroundAttachment {
    #[default]
    Scroll,
    Fixed,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BackgroundOrigin {
    #[default]
    BorderBox,
    PaddingBox,
    ContentBox,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BackgroundClip {
    #[default]
    BorderBox,
    PaddingBox,
    ContentBox,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub fn black() -> Self {
        Self { r: 0, g: 0, b: 0, a: 255 }
    }

    pub fn white() -> Self {
        Self { r: 255, g: 255, b: 255, a: 255 }
    }

    pub fn transparent() -> Self {
        Self { r: 0, g: 0, b: 0, a: 0 }
    }

    pub fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FontStyle {
    pub family: String,
    pub size: f32,
    pub weight: FontWeight,
    pub style: FontStyleType,
    pub stretch: FontStretch,
    pub line_height: f32,
    pub letter_spacing: f32,
    pub word_spacing: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FontWeight {
    Thin = 100,
    ExtraLight = 200,
    Light = 300,
    Normal = 400,
    Medium = 500,
    SemiBold = 600,
    Bold = 700,
    ExtraBold = 800,
    Black = 900,
}

impl Default for FontWeight {
    fn default() -> Self {
        FontWeight::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FontStyleType {
    Normal,
    Italic,
    Oblique,
}

impl Default for FontStyleType {
    fn default() -> Self {
        FontStyleType::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FontStretch {
    UltraCondensed,
    ExtraCondensed,
    Condensed,
    SemiCondensed,
    Normal,
    SemiExpanded,
    Expanded,
    ExtraExpanded,
    UltraExpanded,
}

impl Default for FontStretch {
    fn default() -> Self {
        FontStretch::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TextAlign {
    Start,
    End,
    Left,
    Right,
    Center,
    Justify,
    MatchParent,
}

impl Default for TextAlign {
    fn default() -> Self {
        TextAlign::Start
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VerticalAlign {
    Baseline,
    Sub,
    Super,
    Top,
    TextTop,
    Middle,
    Bottom,
    TextBottom,
    Length(f32),
    Percentage(f32),
}

impl Default for VerticalAlign {
    fn default() -> Self {
        VerticalAlign::Baseline
    }
}

/// The inline base direction of a box (`direction`, css-writing-modes-3 §2.1).
///
/// Grid needs it because the column axis runs along the inline axis: `rtl`
/// lays the column tracks out right-to-left and moves an item's inline-start
/// edge to the right side of its grid area (css-grid-1 §9.1 note).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    Ltr,
    Rtl,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WhiteSpace {
    Normal,
    Nowrap,
    Pre,
    PreWrap,
    PreLine,
    BreakSpaces,
}

impl Default for WhiteSpace {
    fn default() -> Self {
        WhiteSpace::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Overflow {
    Visible,
    Hidden,
    Scroll,
    Auto,
    Clip,
}

impl Default for Overflow {
    fn default() -> Self {
        Overflow::Visible
    }
}

/// The flex container's and the flex item's flex properties in one struct.
///
/// The container reads `direction`/`wrap`/`justify_content`/`align_items`/
/// `align_content`/`gap`; an item reads `grow`/`shrink`/`basis` plus its own
/// `order` and `align_self` (css-flexbox-1 §5.4/§8.3). `order` defaults to 0
/// and `align_self` to `Normal`, which falls back to the container's
/// `align-items` — so both are no-ops until a style sets them.
#[derive(Debug, Clone, Default)]
pub struct FlexStyle {
    pub direction: FlexDirection,
    pub wrap: FlexWrap,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    pub align_content: AlignContent,
    pub gap: f32,
    pub row_gap: f32,
    pub column_gap: f32,
    pub grow: f32,
    pub shrink: f32,
    pub basis: Width,
    /// `order` — the item's ordinal position in the container. Items are
    /// laid out in ascending `order`, ties keeping document order
    /// (css-flexbox-1 §5.4).
    pub order: i32,
    /// `align-self` — the item's own cross-axis alignment, overriding the
    /// container's `align-items` when it is not `Normal` (css-flexbox-1 §8.3).
    pub align_self: AlignItems,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlexDirection {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

impl Default for FlexDirection {
    fn default() -> Self {
        FlexDirection::Row
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlexWrap {
    NoWrap,
    Wrap,
    WrapReverse,
}

impl Default for FlexWrap {
    fn default() -> Self {
        FlexWrap::NoWrap
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JustifyContent {
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Start,
    End,
    Left,
    Right,
    Normal,
}

impl Default for JustifyContent {
    fn default() -> Self {
        JustifyContent::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlignItems {
    FlexStart,
    FlexEnd,
    Center,
    Stretch,
    Baseline,
    Start,
    End,
    SelfStart,
    SelfEnd,
    Normal,
}

impl Default for AlignItems {
    fn default() -> Self {
        AlignItems::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlignContent {
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Stretch,
    Start,
    End,
    Normal,
}

impl Default for AlignContent {
    fn default() -> Self {
        AlignContent::Normal
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GridStyle {
    pub template_columns: Vec<TrackSize>,
    pub template_rows: Vec<TrackSize>,
    /// Named lines of the explicit column grid: `column_line_names[i]` are
    /// the `<custom-ident>`s attached *before* column track `i` (the final
    /// entry holds the trailing names). Always `template_columns.len() + 1`
    /// long when the grid came from a css track list (see
    /// [`crate::grid_map::grid_style`]); empty when unnamed.
    pub column_line_names: Vec<Vec<String>>,
    /// Named lines of the explicit row grid — same shape as
    /// [`GridStyle::column_line_names`] for the rows.
    pub row_line_names: Vec<Vec<String>>,
    pub template_areas: Vec<String>,
    pub auto_columns: TrackSize,
    pub auto_rows: TrackSize,
    pub auto_flow: GridAutoFlow,
    pub gap: f32,
    pub row_gap: f32,
    pub column_gap: f32,
    /// `justify-content` — distribution of the column tracks in the free
    /// space of the grid container's inline size (css-grid-1 §7.1/§12.9).
    pub justify_content: JustifyContent,
    /// `align-content` — distribution of the row tracks in the free space of
    /// the grid container's block size (css-grid-1 §7.1/§12.9).
    pub align_content: AlignContent,
    /// `justify-items` — default inline-axis alignment of the items inside
    /// their grid areas (css-grid-1 §10.3).
    pub justify_items: AlignItems,
    /// `align-items` — default block-axis alignment of the items inside
    /// their grid areas (css-grid-1 §10.3).
    pub align_items: AlignItems,
}

/// One `<grid-line>` value (css-grid-1 §8.1): the placement of one side of a
/// grid item (`grid-row-start` / `grid-column-end` / …).
///
/// `Named`/`SpanNamed`/`LineNamed` carry the `<custom-ident>`; resolution
/// against the explicit grid's named lines and areas happens in
/// [`crate::grid`], which falls back to `Auto` for a name no line carries
/// (css-grid-1 §8.1: "if a name is given as a `<custom-ident>`, only lines
/// with that name are counted"). 1:1 with `css::grid::GridLine` via
/// [`crate::grid_map::grid_line`].
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GridLine {
    /// `auto` — placed by the auto-placement algorithm.
    #[default]
    Auto,
    /// A definite line number. 1-based; negative values count from the end
    /// (`-1` is the last line of the explicit grid).
    Line(i32),
    /// `span <integer>` with no definite line.
    Span(u32),
    /// A definite line plus a span (`<line> span <n>` / `span <n> <line>`).
    /// The line is the *start* line when positive and the *end* line when
    /// negative (css-grid-1 §8.3).
    LineSpan(i32, u32),
    /// `span <n> <custom-ident>` — a span anchored at a named line.
    SpanNamed(u32, String),
    /// A named line (`<custom-ident>`), or a named grid area.
    Named(String),
    /// A definite line filtered by a name (`<line> <custom-ident>`): the
    /// number counts *only* the lines carrying `name` (css-grid-1 §8.1), so
    /// `LineNamed(2, "mid")` is the second line named `mid`.
    LineNamed(i32, String),
}

impl GridLine {
    /// True when the placement carries no definite line (`auto`).
    pub fn is_auto(&self) -> bool {
        matches!(self, GridLine::Auto)
    }

    /// The span this placement contributes, if any (`span <n>`).
    pub fn span(&self) -> Option<u32> {
        match self {
            GridLine::Span(n) | GridLine::LineSpan(_, n) | GridLine::SpanNamed(n, _) => Some(*n),
            _ => None,
        }
    }

    /// The definite line number this placement carries, if any.
    pub fn line(&self) -> Option<i32> {
        match self {
            GridLine::Line(l) | GridLine::LineSpan(l, _) | GridLine::LineNamed(l, _) => Some(*l),
            _ => None,
        }
    }

    /// The named line / area this placement references, if any.
    pub fn name(&self) -> Option<&str> {
        match self {
            GridLine::Named(n) | GridLine::SpanNamed(_, n) | GridLine::LineNamed(_, n) => {
                Some(n.as_str())
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum TrackSize {
    #[default]
    Auto,
    MinContent,
    MaxContent,
    FitContent(f32),
    Length(f32),
    Percentage(f32),
    Fraction(f32),
    MinMax(Box<TrackSize>, Box<TrackSize>),
}

/// `grid-auto-flow` (css-grid-1 §7.1).
///
/// `Dense` and `RowDense` are the same placement (row-major, dense packing)
/// and the placement engine treats them identically. CSS only ever spells it
/// `row dense` / `dense` (`css::grid::GridAutoFlow` normalizes the bare
/// `dense` keyword to `RowDense`), so [`crate::grid_map::auto_flow`] maps
/// `RowDense` → `Dense`: `Dense` is the spelling a css→layout bridge
/// produces, `RowDense` stays accepted for callers that construct styles
/// directly (the golden-corpus harness does).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GridAutoFlow {
    Row,
    Column,
    Dense,
    RowDense,
    ColumnDense,
}

impl Default for GridAutoFlow {
    fn default() -> Self {
        GridAutoFlow::Row
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Clear {
    None,
    Left,
    Right,
    Both,
}

impl Default for Clear {
    fn default() -> Self {
        Clear::None
    }
}

#[derive(Debug, Clone)]
pub struct BoxLayoutBox {
    pub origin: Point,
    pub size: Size,
    pub margin: BoxEdges,
    pub padding: BoxEdges,
    pub border: BoxEdges,
    pub content_rect: Rect,
    pub padding_rect: Rect,
    pub border_rect: Rect,
    pub margin_rect: Rect,
}

impl BoxLayoutBox {
    pub fn new() -> Self {
        Self {
            origin: Point::zero(),
            size: Size::zero(),
            margin: BoxEdges::default(),
            padding: BoxEdges::default(),
            border: BoxEdges::default(),
            content_rect: Rect::zero(),
            padding_rect: Rect::zero(),
            border_rect: Rect::zero(),
            margin_rect: Rect::zero(),
        }
    }

    pub fn update_rects(&mut self) {
        self.content_rect = Rect::new(
            Point::new(self.origin.x + self.padding.left + self.border.left,
                       self.origin.y + self.padding.top + self.border.top),
            Size::new(self.size.width - self.padding.left - self.padding.right - self.border.left - self.border.right,
                      self.size.height - self.padding.top - self.padding.bottom - self.border.top - self.border.bottom),
        );
        self.padding_rect = Rect::new(
            Point::new(self.origin.x + self.border.left, self.origin.y + self.border.top),
            Size::new(self.size.width - self.border.left - self.border.right,
                      self.size.height - self.border.top - self.border.bottom),
        );
        self.border_rect = Rect::new(self.origin, self.size);
        self.margin_rect = Rect::new(
            Point::new(self.origin.x - self.margin.left, self.origin.y - self.margin.top),
            Size::new(self.size.width + self.margin.left + self.margin.right,
                      self.size.height + self.margin.top + self.margin.bottom),
        );
    }
}