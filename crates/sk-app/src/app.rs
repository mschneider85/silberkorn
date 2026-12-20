//! Application state, editing (undo/redo, copy/apply), events, shortcuts and toolbar.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sk_core::catalog::{self, Catalog, Filter, ImageRecord, Scope, SortKey};
use sk_core::export::ExportRecipe;
use sk_core::image::LinearImage;
use sk_core::params::{Adjustments, WbMode, WhiteBalance};
use sk_core::pipeline::{Histogram, Processor};
use sk_core::raw::RawMeta;
use sk_core::session::Session;
use sk_core::sidecar::{self, ColorLabel, Sidecar};
use sk_core::styles::Style;
use egui::{Key, Modifiers, TextureHandle, TextureOptions, Ui, Vec2};
use serde::{Deserialize, Serialize};

use crate::library::{CatalogLists, LibraryUi};
use crate::session::{PendingAction, SessionUi};
use crate::workers::{Event, ExportJob, RenderJob, Workers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Library,
    Lens,
    Exposure,
    Color,
    Details,
    Effects,
    Layers,
    Retouch,
    Metadata,
    Styles,
    History,
    Output,
}

impl Tab {
    /// In rail order: organizing, developing, presets and history, output.
    pub const ALL: [Tab; 12] = [
        Tab::Library,
        Tab::Metadata,
        Tab::Lens,
        Tab::Exposure,
        Tab::Color,
        Tab::Details,
        Tab::Effects,
        Tab::Layers,
        Tab::Retouch,
        Tab::Styles,
        Tab::History,
        Tab::Output,
    ];

    /// Tabs whose tools only change the whole image: disabled while a layer is chosen.
    pub fn edits_image(self) -> bool {
        matches!(self, Tab::Lens | Tab::Effects | Tab::Retouch | Tab::Styles)
    }

    /// Tabs whose tools work on the chosen layer (marked in the rail while one is).
    pub fn on_layers(self) -> bool {
        matches!(self, Tab::Exposure | Tab::Color | Tab::Details | Tab::Layers)
    }

    /// Group of the tab in the rail; groups are set apart by a gap.
    pub fn group(self) -> u8 {
        match self {
            Tab::Library | Tab::Metadata => 0,
            Tab::Lens | Tab::Exposure | Tab::Color | Tab::Details | Tab::Effects | Tab::Layers | Tab::Retouch => 1,
            Tab::Styles | Tab::History => 2,
            Tab::Output => 3,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Tab::Library => "Bibliothek",
            Tab::Lens => "Objektiv & Geometrie",
            Tab::Exposure => "Belichtung",
            Tab::Color => "Farbe",
            Tab::Details => "Details",
            Tab::Effects => "Effekte",
            Tab::Layers => "Ebenen",
            Tab::Retouch => "Retusche",
            Tab::Metadata => "Metadaten",
            Tab::Styles => "Stile",
            Tab::History => "Verlauf",
            Tab::Output => "Ausgabe",
        }
    }

    /// Label under the icon in the tab rail.
    pub fn short_title(self) -> &'static str {
        match self {
            Tab::Library => "Bibliothek",
            Tab::Lens => "Objektiv",
            Tab::Exposure => "Belichtung",
            Tab::Color => "Farbe",
            Tab::Details => "Details",
            Tab::Effects => "Effekte",
            Tab::Layers => "Ebenen",
            Tab::Retouch => "Retusche",
            Tab::Metadata => "Metadaten",
            Tab::Styles => "Stile",
            Tab::History => "Verlauf",
            Tab::Output => "Ausgabe",
        }
    }

    /// Ctrl+1 … Ctrl+0 for the first ten tabs in rail order; the history is skipped (it is also in
    /// the side column), the output has none left (export has its own shortcut).
    pub fn key(self) -> Option<Key> {
        const KEYS: [Key; 10] = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9, Key::Num0];
        let i = Tab::ALL.into_iter().filter(|t| *t != Tab::History).position(|t| t == self)?;
        KEYS.get(i).copied()
    }

    pub fn icon(self) -> &'static str {
        use crate::theme::icon;
        match self {
            Tab::Library => icon::IMAGES,
            Tab::Lens => icon::APERTURE,
            Tab::Exposure => icon::SUN,
            Tab::Color => icon::PALETTE,
            Tab::Details => icon::MAGNIFYING_GLASS_PLUS,
            Tab::Effects => icon::SHOOTING_STAR,
            Tab::Layers => icon::STACK,
            Tab::Retouch => icon::BANDAIDS,
            Tab::Metadata => icon::ARTICLE,
            Tab::Styles => icon::SWATCHES,
            Tab::History => icon::CLOCK_COUNTER_CLOCKWISE,
            Tab::Output => icon::EXPORT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurveChannel {
    Rgb,
    /// Brightness only, colors stay (see `Curves::luma`).
    Luma,
    Red,
    Green,
    Blue,
}

impl CurveChannel {
    pub const ALL: [CurveChannel; 5] = [CurveChannel::Rgb, CurveChannel::Luma, CurveChannel::Red, CurveChannel::Green, CurveChannel::Blue];

    pub fn label(self) -> &'static str {
        match self {
            CurveChannel::Rgb => "RGB",
            CurveChannel::Luma => "Luma",
            CurveChannel::Red => "Rot",
            CurveChannel::Green => "Grün",
            CurveChannel::Blue => "Blau",
        }
    }

    pub fn curve_mut(self, c: &mut sk_core::params::Curves) -> &mut sk_core::params::Curve {
        match self {
            CurveChannel::Rgb => &mut c.rgb,
            CurveChannel::Luma => &mut c.luma,
            CurveChannel::Red => &mut c.red,
            CurveChannel::Green => &mut c.green,
            CurveChannel::Blue => &mut c.blue,
        }
    }
}

/// The image open in the viewer.
pub struct Current {
    pub meta: Arc<RawMeta>,
    pub preview: Arc<LinearImage>,
    /// Full-resolution camera image, loaded in the background for 100 % viewing.
    pub full: Option<Arc<LinearImage>>,
    pub adjustments: Adjustments,
    /// Last state pushed to the undo stack / sidecar.
    pub committed: Adjustments,
    pub rating: u8,
    pub color_label: ColorLabel,
    pub keywords: Vec<String>,
    pub as_shot_temp_tint: (f32, f32),
    pub snapshots: Vec<sk_core::sidecar::Snapshot>,
    /// Why the sidecar couldn't be read when the image was opened: then nothing is saved, so
    /// that the stored settings aren't replaced with the defaults shown instead.
    pub unreadable: Option<String>,
}

/// Undo steps kept per image (each a full copy of the adjustments; masks are shared).
pub(crate) const UNDO_LIMIT: usize = 500;

/// An image that can be shown without loading: recently viewed or prefetched (see `App::prepared`).
struct Ready {
    meta: Arc<RawMeta>,
    preview: Arc<LinearImage>,
    adjustments: Adjustments,
    /// Rendering with `adjustments`, if still valid (with its pixels, when known).
    rendered: Option<Rendering>,
}

/// A rendering kept for later: texture, histogram and pixels (for the values under the mouse and
/// the scopes).
type Rendering = (TextureHandle, Histogram, Option<Arc<egui::ColorImage>>);

/// Edit version, view region with its reduction, and grid tiles (in order) of a tile request.
pub(crate) type TileKey = (u64, Option<(sk_core::geometry::Region, usize)>, Vec<(usize, usize)>);

/// A window that was maximized before full screen.
enum Restore {
    /// Maximize again via egui (it was un-maximized the ordinary way).
    Maximize,
    /// Windows: maximize again in one step, with this normal rect.
    Placement(crate::window_placement::NormalRect),
}

/// A full screen switch in progress (see `App::screen_transition`).
pub(crate) struct ScreenTransition {
    started: Instant,
    /// Window size when the switch was requested; the new size must differ from it.
    initial: egui::Rect,
    /// Screen rect of the last frame and for how many frames it hasn't changed.
    last: Option<egui::Rect>,
    stable_frames: u32,
}

/// The window counts as settled after this many frames without a size change ...
const SETTLED_FRAMES: u32 = 2;
/// ... or after this time at the latest.
const TRANSITION_MAX: Duration = Duration::from_millis(600);
/// Fade-in of the image after the switch.
const FADE_IN: Duration = Duration::from_millis(150);

/// The last `App::proof_key` (it is asked for every frame): computed again when the recipe
/// changes; the logo file is looked at at most once a second.
#[derive(Default)]
struct ProofKeyCache {
    recipe: Option<sk_core::export::ExportRecipe>,
    gamut: bool,
    stamp: Option<(u64, std::time::SystemTime)>,
    checked: Option<Instant>,
    key: Option<u64>,
}

/// A finished proof of the current image (see `App::proof_view`).
#[derive(Clone)]
pub struct ProofView {
    pub version: u64,
    pub key: u64,
    /// The image and its settings the proof was made of (see `proof_state`).
    pub state: Option<(PathBuf, u64)>,
    pub texture: TextureHandle,
    /// Size of the exported image and its file.
    pub width: usize,
    pub height: usize,
    pub file_size: usize,
}

/// How many proofs are kept (each a texture of up to the export size).
const PROOF_CACHE_MAX: usize = 3;
/// How many recently viewed or prefetched images are kept in memory.
const READY_MAX: usize = 6;
/// The full resolution is only decoded once the user stays on an image this long (or zooms in),
/// so that stepping through images isn't slowed down by it.
const FULL_DELAY: Duration = Duration::from_millis(400);

/// Full-resolution rendering of the current image in a grid of `workers::TILE`-sized tiles,
/// drawn over the preview when zoomed in. Kept until the next edit, so zooming and panning
/// don't render anything again.
#[derive(Default)]
pub struct Tiles {
    /// Edit version the grid tiles were rendered for.
    pub version: u64,
    /// Output size at full resolution.
    pub full_size: (usize, usize),
    pub textures: HashMap<(usize, usize), TextureHandle>,
    /// Focus mask of the grid tiles (when it was on while they were rendered).
    pub focus: HashMap<(usize, usize), crate::focus::FocusMap>,
    /// The visible region, rendered first when zooming in and while dragging a control
    /// (drawn over the grid).
    pub view: Option<ViewTile>,
    /// The view tile's texture is also in [`KeptTiles`]: the next view rendering gets a texture
    /// of its own instead of replacing it.
    pub view_kept: bool,
}

/// The tiles of before Shift was held on a tool's reset button, shown again at once when it is
/// let go (nothing else can change meanwhile).
pub struct KeptTiles {
    generation: u64,
    adjustments: Adjustments,
    full_size: (usize, usize),
    textures: HashMap<(usize, usize), TextureHandle>,
    view: Option<(sk_core::geometry::Region, TextureHandle)>,
}

pub struct ViewTile {
    /// In full-resolution output pixels.
    pub region: sk_core::geometry::Region,
    /// The texture has 1/`level` of the region's size (drafts while dragging).
    pub level: usize,
    pub version: u64,
    pub texture: TextureHandle,
    pub focus: Option<crate::focus::FocusMap>,
}

/// Smallest and largest thumbnail size in the grid.
pub const GRID_THUMB: (f32, f32) = (110.0, 420.0);

/// Settings persisted between sessions.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    last_folder: Option<PathBuf>,
    /// Session file that was open when the app was closed.
    last_session: Option<PathBuf>,
    recent_sessions: Vec<PathBuf>,
    /// Legacy single recipe (before multiple recipes existed).
    recipe: Option<ExportRecipe>,
    recipes: Vec<ExportRecipe>,
    sort: SortKey,
    sort_desc: bool,
    /// The navigator (minimap) is on by default.
    hide_navigator: bool,
    focus_sensitivity: Option<f32>,
    guides: crate::guides::Guides,
    rename_template: String,
    /// The image selected when the app was closed.
    last_image: Option<PathBuf>,
    /// Write rating, label and keywords into XMP sidecars automatically.
    write_xmp: bool,
    viewer_window: crate::viewer_window::ViewerWindow,
    softproof: sk_core::softproof::ProofSettings,
    print: sk_core::print::PrintSettings,
    hdr_options: sk_core::hdr::HdrOptions,
    long_exposure_options: sk_core::long_exposure::LongExposureOptions,
    pano_options: sk_core::panorama::PanoramaOptions,
    auto_options: sk_core::auto::AutoOptions,
    look_options: sk_core::look_match::LookOptions,
    /// The references of "Look angleichen".
    look_refs: Vec<crate::look::LookRef>,
    /// AI on the graphics card (if available).
    ai_gpu: Option<bool>,
    /// Development pipeline on the graphics card (if available).
    develop_gpu: Option<bool>,
    brushes: crate::layers::Brushes,
    /// Thumbnail size in the grid.
    grid_thumb: Option<f32>,
    side_column: crate::side_column::SideColumn,
    /// The edge of the viewer with the bar under the tools.
    bar_dock: crate::crop::BarDock,
    /// Shortcuts changed by the user, by command id (see `commands::saved_bindings`).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    shortcuts: std::collections::BTreeMap<String, Vec<String>>,
    /// Styles as a list instead of the grid of previews.
    style_list: bool,
    /// A folder shows only its own pictures, not those of its subfolders.
    folder_only: bool,
    /// No check for a new version at startup.
    update_check_off: bool,
    /// Last automatic update check, in seconds since 1970.
    update_last_check: Option<u64>,
    /// Version the user skipped.
    update_skipped: Option<String>,
    /// Newest version the banner announced (it shows once per version).
    update_announced: Option<String>,
    /// Watch the open folder for new pictures (see `hot_folder`).
    watch_folder: bool,
    /// While watching, new pictures are not opened.
    watch_no_open: bool,
    /// Size limit of the preview cache in GB (`None`: the default).
    cache_limit_gb: Option<u64>,
    /// Choices of the catalog import.
    import: crate::import::ImportOptions,
    viewer_background: ViewerBackground,
    info_overlay: InfoOverlay,
    scope_view: crate::scopes::ScopeView,
}

/// Information about the picture over it (I switches): off, short, or with everything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InfoOverlay {
    #[default]
    Off,
    /// Name and exposure.
    Short,
    /// Also camera, lens, date and size.
    Full,
}

/// What the image is shown on (right-click beside it): the surroundings change how bright an
/// image looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewerBackground {
    /// The theme's dark grey (black in full screen).
    #[default]
    Standard,
    Black,
    Grey,
    White,
}

impl ViewerBackground {
    pub const ALL: [ViewerBackground; 4] = [ViewerBackground::Standard, ViewerBackground::Black, ViewerBackground::Grey, ViewerBackground::White];

    pub fn label(self) -> &'static str {
        match self {
            ViewerBackground::Standard => "Dunkelgrau",
            ViewerBackground::Black => "Schwarz",
            ViewerBackground::Grey => "Mittelgrau",
            ViewerBackground::White => "Weiß",
        }
    }

    /// The color (`fullscreen`: the standard is black there).
    pub fn color(self, fullscreen: bool) -> egui::Color32 {
        match self {
            ViewerBackground::Standard if fullscreen => egui::Color32::from_gray(10),
            ViewerBackground::Standard => crate::theme::VIEWER,
            ViewerBackground::Black => egui::Color32::from_gray(0),
            // Middle grey of the display (sRGB 119 is 18 % reflectance).
            ViewerBackground::Grey => egui::Color32::from_gray(119),
            ViewerBackground::White => egui::Color32::from_gray(245),
        }
    }
}

/// Thumbnail textures kept at most (see `App::trim_thumbs`).
pub(crate) const MAX_THUMBS: usize = 2000;

/// `sc` with settings of an image that couldn't be saved yet (`unsaved`): they win over the file.
pub(crate) fn with_unsaved(unsaved: Option<&Sidecar>, sc: Sidecar) -> Sidecar {
    match unsaved {
        Some(u) => Sidecar { rating: u.rating, color_label: u.color_label, keywords: u.keywords.clone(), adjustments: u.adjustments.clone(), ..sc },
        None => sc,
    }
}

fn settings_path() -> Option<PathBuf> {
    Some(sk_core::paths::config_dir().join("settings.json"))
}

/// Reads the settings. A file that can't be parsed (e.g. written by a newer version) is kept as
/// `settings.json.bak` before the defaults replace it, so recipes and brushes aren't lost for
/// good; the error is returned as a status message.
fn load_settings(path: &Path) -> (Settings, Option<String>) {
    let Ok(text) = std::fs::read_to_string(path) else { return (Settings::default(), None) };
    match serde_json::from_str(&text) {
        Ok(s) => (s, None),
        Err(e) => {
            let mut backup = path.as_os_str().to_owned();
            backup.push(".bak");
            let kept = std::fs::rename(path, &backup).is_ok();
            log::warn!("Einstellungen nicht lesbar: {e}");
            let note = if kept { format!(", gesichert als {}", Path::new(&backup).display()) } else { String::new() };
            (Settings::default(), Some(format!("Einstellungen nicht lesbar ({e}){note}")))
        }
    }
}

/// Area the brush changed, from edit version `base` (exclusive) to `version`: 0..1 of the
/// shown image.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Painted {
    pub base: u64,
    pub version: u64,
    pub rect: egui::Rect,
}

pub struct App {
    pub(crate) workers: Workers,
    persist_settings: bool,
    /// The catalog database, or the session database while a session is open.
    pub(crate) catalog: Option<Catalog>,
    /// Database used when no session is open.
    pub(crate) global_catalog: PathBuf,
    /// Keeps the settings of the catalog's images (see `catalog::CatalogStore`); in the catalog
    /// it takes in an image of a folder that was only browsed when it is first edited.
    pub(crate) settings_store: Option<Arc<sk_core::catalog::CatalogStore>>,
    pub session: Option<Session>,
    pub recent_sessions: Vec<PathBuf>,
    pub session_ui: SessionUi,
    /// Action chosen in a browser context menu, run after the browser has been drawn.
    pub pending: Option<PendingAction>,
    pub lists: CatalogLists,
    pub library_ui: LibraryUi,
    pub styles: Vec<Style>,
    /// Built-in film looks with descriptions (see `styles::film_simulations`).
    pub film_looks: Vec<(Style, &'static str)>,
    /// Shown instead of the real adjustments while the pointer is over a style.
    pub(crate) style_preview: Option<Adjustments>,
    /// A style row is hovered this frame (otherwise the preview ends).
    pub(crate) style_hovered: bool,
    pub(crate) style_grid: crate::style_grid::StyleGrid,
    /// The snapshots as previews (see `style_grid`).
    pub(crate) snapshot_grid: crate::style_grid::SnapshotGrid,
    /// Styles as a list instead of the grid of previews.
    pub(crate) style_list: bool,
    /// Which styles already act on the image (see `style_panel`).
    pub(crate) style_applied: Option<crate::style_panel::AppliedCache>,
    /// A folder shows the pictures of its subfolders too (setting "Unterordner einbeziehen").
    pub(crate) include_subfolders: bool,
    /// Lensfun profiles, read in the background at startup.
    pub lens_db: Option<Arc<Vec<sk_core::lensfun::LensProfile>>>,
    pub lens_db_downloading: bool,
    /// Lensfun profile name for an EXIF lens name (the search takes about a millisecond).
    pub lens_match: Option<(String, Option<String>)>,

    // browser
    pub scope: Scope,
    pub filter: Filter,
    pub sort: SortKey,
    pub sort_desc: bool,
    pub folder: PathBuf,
    /// Last folder browsed outside a session (restored when the session is closed).
    pub(crate) catalog_folder: PathBuf,
    pub folder_input: String,
    pub subdirs: Vec<PathBuf>,
    pub entries: Vec<ImageRecord>,
    /// Indices into `entries` that pass the filter, in display order.
    pub visible: Vec<usize>,
    pub selection: HashSet<PathBuf>,
    /// Stacks shown with all their images (see `stacks.rs`); others show only their top image.
    pub expanded_stacks: HashSet<String>,
    /// Number of images in each stack of `entries`.
    pub stack_sizes: HashMap<String, usize>,
    pub auto_stack: Option<crate::stacks::AutoStackDialog>,
    pub thumbs: HashMap<PathBuf, TextureHandle>,
    /// When each thumbnail was last drawn (egui pass), to drop the oldest beyond [`MAX_THUMBS`].
    pub(crate) thumb_seen: HashMap<PathBuf, u64>,
    pub thumb_requested: HashSet<PathBuf>,
    pub grid_view: bool,
    pub index_progress: Option<(usize, usize)>,
    /// Background generation of viewer previews.
    pub proxy_progress: Option<(usize, usize)>,

    // viewer / editing
    pub current: Option<Current>,
    pub loading: Option<PathBuf>,
    pub load_error: Option<String>,
    generation: u64,
    pub texture: Option<TextureHandle>,
    /// The pixels of `texture` (sRGB), for the values under the mouse.
    pub(crate) shown_image: Option<Arc<egui::ColorImage>>,
    /// The displayed color under the mouse (0..255), shown in the histogram.
    pub(crate) hover_rgb: Option<[u8; 3]>,
    /// The tonal range of the slider under the mouse, marked in the histogram.
    pub(crate) hover_zone: Option<crate::widgets::ToneZone>,
    /// Edit version of the rendering in `texture`.
    texture_version: u64,
    /// `texture` is a half-resolution draft (made while dragging a control).
    pub(crate) texture_draft: bool,
    /// Size of the full (non-draft) rendering: the coordinate system of the viewer, also
    /// while a smaller draft texture is shown.
    pub view_size: Option<Vec2>,
    /// The viewer shows the image magnified (full-resolution renderings cover the screen).
    pub(crate) view_magnified: bool,
    /// Shown while the selected image is loading or rendering: its thumbnail, then its
    /// cached preview or camera JPEG.
    pub placeholder: Option<TextureHandle>,
    /// Recently viewed and prefetched images, most recent last.
    prepared: Vec<Ready>,
    /// Files moved or renamed so far: results requested before may belong to another file now
    /// going by the same path.
    pub(crate) relocations: u64,
    /// Generation for which neighbours have been prefetched.
    prefetched_for: u64,
    /// Direction of the last step through the images (for prefetching).
    step_dir: isize,
    /// When to start decoding the full resolution of the current image.
    full_due: Option<Instant>,
    pub histogram: Option<Histogram>,
    pub tab: Tab,
    /// The tab of the last frame, to notice a change of tab.
    tab_shown: Tab,
    pub curve_channel: CurveChannel,
    /// Channel shown in the levels (not `Luma`).
    pub levels_channel: CurveChannel,
    pub levels_hist: crate::levels::LevelsHistogram,
    /// Selected hue band in the color editor.
    pub color_band: usize,
    /// Color editor view: all colors for one property, or one color with all properties.
    pub color_view: crate::develop_tools::ColorView,
    pub balance_view: crate::develop_tools::BalanceView,
    /// The selected color range of one's own in the color editor.
    pub color_zone: usize,
    /// What the color pipette (`picking_skin`) picks: the skin tone or a color range.
    pub color_pick: crate::develop_tools::ColorPick,
    pub picking_wb: bool,
    /// Zielkorrektur: dragging in the image changes the curve or the color bands under the mouse.
    pub target_tool: Option<crate::target_tool::TargetTool>,
    /// What the running drag of the Zielkorrektur changes.
    pub(crate) target_grip: Option<crate::target_tool::Grip>,
    /// The skin tone pipette is active (color tab).
    pub picking_skin: bool,
    /// The focus pipette of the lens blur is active (details tab).
    pub picking_focus: bool,
    /// Active crop tool state (the viewer shows the uncropped frame).
    pub crop_tool: Option<crate::crop::CropTool>,
    pub straighten_tool: Option<crate::crop::StraightenTool>,
    /// Until when (egui time) the viewer shows a grid: while the straighten or keystone sliders move.
    pub slider_grid_until: f64,
    pub local_tool: Option<crate::layers::LocalTool>,
    pub local_drag: crate::layers::LocalDrag,
    pub active_layer: Option<usize>,
    /// Layer whose name is being edited in the layer list.
    pub(crate) renaming_layer: Option<crate::layers::Rename>,
    /// Gradient of the active layer shown with its handles (linear and radial tools).
    pub(crate) selected_gradient: Option<crate::gradients::GradRef>,
    /// Settings of each brush tool.
    pub brushes: crate::layers::Brushes,
    /// Brush settings changed at this time (saved once they rest).
    pub(crate) brushes_changed_at: Option<Instant>,
    /// Painted area of the remove tool as shown (stroke key, texture, area).
    pub(crate) remove_overlay: Option<(u64, TextureHandle, [f32; 4])>,
    /// Guide for automatic masking in the viewer (generation, guide).
    pub(crate) auto_guide: Option<(u64, Arc<sk_core::brush::AutoGuide>)>,
    pub selected_spot: Option<usize>,
    /// The chosen area of the remove tool (index into `Adjustments::removals`).
    pub selected_removal: Option<usize>,
    /// What painting does to a chosen retouch or removal area (see `AreaPaint`), switched on
    /// for the area chosen then (`selected_spot`, `selected_removal`); see `App::area_paint_now`.
    pub area_paint: crate::layers::AreaPaint,
    pub(crate) area_paint_on: (Option<usize>, Option<usize>),
    /// How the stroke being painted acts, fixed when it starts (with Shift or Alt).
    pub(crate) stroke_paint: crate::layers::AreaPaint,
    /// Alt-clicked with Reparieren or Klonen and no area chosen: the source of the next one.
    pub(crate) next_source: Option<[f32; 2]>,
    pub show_mask: bool,
    /// Small pictures of the layers' masks for the Ebenen tab, by layer id: (mask key, texture).
    pub(crate) mask_thumbs: HashMap<u32, (u64, egui::TextureHandle)>,
    /// The mask is shown while the pointer is over the layer bar above the tools.
    pub peek_mask: bool,
    /// Mask overlay of the latest render request (see `send_render`).
    rendered_mask_overlay: Option<usize>,
    pub split_view: bool,
    /// Before and after next to each other instead of the divider.
    pub split_side: bool,
    /// Divider position (0..1 of the image width).
    pub split_pos: f32,
    pub split_dragging: bool,
    /// Shown while a Speed Edit key is held.
    pub speed_message: Option<String>,
    pub zoom_blocked_until: f64,
    pub before_texture: Option<TextureHandle>,
    pub(crate) before_key: Option<u64>,
    /// The visible part of the before image at a higher resolution than its preview (zoomed
    /// in), rendered for `before_key`; and the part last asked for (key, part, width).
    pub(crate) before_detail: Option<crate::compare::CompareDetail>,
    pub(crate) before_detail_requested: Option<(u64, egui::Rect, f32)>,
    pub magic_tolerance: f32,
    /// Strokes of the remove tool not yet filled (or being filled).
    pub remove_strokes: Vec<sk_core::params::BrushStroke>,
    /// The removal (its id) that `remove_strokes` replace once filled: it is being extended
    /// or made smaller.
    pub(crate) remove_replaces: Option<u64>,
    pub inpaint_busy: bool,
    pub removal_progress: f32,
    pub settings: crate::settings_window::SettingsWindow,
    /// Size limit of the preview cache chosen in the settings, in GB.
    pub(crate) cache_limit_gb: Option<u64>,
    /// Sizes of the caches while "Speicherplatz" is open (see `storage.rs`).
    pub(crate) storage_sizes: Option<[u64; 4]>,
    pub ai_busy: bool,
    /// The image whose subject mask was last asked for ahead, and the image shown in the Ebenen
    /// tab since when (see `prepare_subject`).
    pub(crate) subject_prepared: Option<u64>,
    pub(crate) subject_shown: Option<(u64, Instant)>,
    /// Masks are computed and networks loaded ahead (not in tests: each would load BiRefNet and
    /// LaMa).
    pub(crate) subject_ahead: bool,
    /// Clicks of the object tool on the active layer (see `layers::ObjectSession`).
    pub object_session: Option<crate::layers::ObjectSession>,
    /// Running search for dust and blemishes: the image and the heal spots found.
    pub spot_search: Option<std::sync::mpsc::Receiver<(PathBuf, Vec<sk_core::params::Spot>)>>,
    /// Drops the running spot search (see `poll_cancelled`).
    pub spot_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 0..1, see `sk_core::spots::find`.
    pub spot_sensitivity: f32,
    pub tiles: Tiles,
    /// Last tile request, to avoid resending identical requests.
    pub(crate) tiles_requested: Option<TileKey>,
    /// Time of the last change to the rendering; tiles outside the view wait until editing pauses.
    pub(crate) edited_at: Instant,
    /// Incremented on every change that affects the rendering.
    pub edit_version: u64,
    /// While key or wheel steps run (see `widgets::take_steps`): the adjustments after the
    /// last step and the control that made it. A change from anything else ends the steps.
    step_base: Option<(Adjustments, egui::Id)>,
    /// `edit` ended the running steps: the change after them is committed right away.
    steps_ended: bool,
    pub pointer_down: bool,
    pub clip_warning: bool,
    /// The grey view of the sharpening, while a slider of Schärfen is held with Alt.
    pub slider_view: Option<sk_core::pipeline::SliderView>,
    pub show_before: bool,
    /// A tool left out of the view while Shift and the mouse button are held on its reset button.
    pub(crate) tool_peek: Option<sk_core::tools::Tool>,
    /// The last new rendering only left a tool out or took it back (see `tool_peek`): the tiles
    /// of before may be shown until the new ones are there (same framing).
    pub(crate) tiles_stale_ok: bool,
    /// See [`KeptTiles`].
    pub(crate) kept_tiles: Option<KeptTiles>,
    render_requested: bool,
    pub(crate) undo: Vec<Adjustments>,
    pub(crate) redo: Vec<Adjustments>,
    /// Sequence numbers of the `undo` and `redo` steps, to order them with `extra_undo`.
    pub(crate) undo_seq: Vec<u64>,
    pub(crate) redo_seq: Vec<u64>,
    pub(crate) next_seq: u64,
    /// Undo steps beyond the open image: several images, metadata (see `undo`).
    pub(crate) extra_undo: Vec<(u64, crate::undo::Step)>,
    pub(crate) extra_redo: Vec<(u64, crate::undo::Step)>,
    /// The step the results of a running auto adjustment or look match join.
    pub(crate) batch_step: Option<u64>,
    /// Set while a result of such a run is written: only those join `batch_step`.
    pub(crate) batch_result: bool,
    /// Number of the running (or last) auto adjustment and look match: results of a run
    /// cancelled or replaced meanwhile carry another one and are dropped.
    pub(crate) auto_run: u64,
    /// Counts the scopes opened; a folder read for an earlier one is dropped.
    pub(crate) scope_run: u64,
    /// The folder of the scope is being read (see `open_scope`).
    pub(crate) folder_loading: bool,
    pub(crate) look_run: u64,
    pub(crate) clipboard: Option<crate::clipboard::Clipboard>,
    pub(crate) copy_dialog: crate::clipboard::CopyDialog,
    pub sidecar_dirty: bool,
    /// Settings whose sidecar couldn't be written (read-only folder, newer version): kept here so
    /// that switching images doesn't lose them, and written again with the next change.
    pub(crate) unsaved: HashMap<PathBuf, Sidecar>,
    pub keyword_input: String,
    /// None = fit to window; otherwise screen pixels per preview pixel.
    pub zoom: Option<f32>,
    pub pan: Vec2,
    pub scroll_to_primary: bool,
    /// Whether the filmstrip was shown last frame; when it appears, it scrolls to the image.
    pub filmstrip_shown: bool,

    // compare view (see `compare.rs`)
    /// Pinned reference image, shown next to the current one; also the source for matching.
    pub compare_ref: Option<PathBuf>,
    /// Several selected images are shown side by side.
    pub multi_view: bool,
    /// Renderings of the other images in the compare view.
    pub(crate) compare_textures: HashMap<PathBuf, TextureHandle>,
    pub(crate) compare_requested: HashSet<PathBuf>,
    /// Zoomed-in parts of the compare images at a higher resolution, and what was asked for.
    pub(crate) compare_details: HashMap<PathBuf, crate::compare::CompareDetail>,
    pub(crate) details_requested: Vec<crate::compare::DetailWant>,
    /// Zoom of all compare cells relative to fitting (1 = fit) ...
    pub compare_zoom: f32,
    /// ... and the image point (0..1) at the center of the cells.
    pub compare_center: Vec2,
    /// What "Look angleichen" sets, and where the look comes from (see `look`).
    pub look_options: sk_core::look_match::LookOptions,
    pub look_refs: Vec<crate::look::LookRef>,
    /// Thumbnails of the references, or why one can't be used.
    pub look_ref_state: HashMap<crate::look::LookRef, crate::look::LookRefState>,
    /// How similar the open image is to the references, and what was last asked for.
    pub look_similarity: Option<crate::look::LookSimilarity>,
    pub look_similarity_asked: Option<(PathBuf, Vec<crate::look::LookRef>)>,
    /// Images still being matched to the look: (done, total).
    pub look_progress: Option<(usize, usize)>,
    /// Stops the running look match (see `poll_cancelled`).
    pub look_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// The last look match of the open image, for its strength slider.
    pub look_mix: Option<crate::look::LookMix>,
    /// Which lines "Linien ziehen" places, the last mode chosen.
    pub keystone_guide_mode: crate::crop::GuideMode,
    /// What the one-click auto adjustment sets.
    pub auto_options: sk_core::auto::AutoOptions,
    /// Images still being adjusted automatically: (done, total).
    pub auto_progress: Option<(usize, usize)>,
    /// Images of the running automatic run on which there was nothing to set, and whether one
    /// failed (its message stays).
    pub auto_missed: usize,
    pub auto_failed: bool,
    /// Stops the running auto adjustment (see `poll_cancelled`).
    pub auto_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// The last auto adjustment of the open image, for its strength slider.
    pub auto_mix: Option<crate::develop_tools::AutoMix>,
    /// Sharp areas are marked in green (focus mask).
    pub focus_mask: bool,
    /// 0..100: higher marks more.
    pub focus_sensitivity: f32,
    pub(crate) focus_maps: HashMap<PathBuf, crate::focus::FocusMap>,
    /// Images whose focus mask is being computed.
    pub(crate) focus_pending: HashSet<PathBuf>,
    /// Focus masks of the thumbnails, and the thumbnails they were requested for.
    pub(crate) thumb_focus: HashMap<PathBuf, crate::focus::FocusMap>,
    pub(crate) thumb_focus_requested: HashSet<PathBuf>,
    /// Generation for which a rendering was requested to compute the focus mask.
    pub(crate) focus_render_for: Option<(u64, u64)>,
    /// Variant waiting for confirmation of its deletion.
    pub confirm_delete_variant: Option<Vec<PathBuf>>,
    pub rename: Option<crate::rename::RenameDialog>,
    pub import: Option<crate::import::ImportDialog>,
    /// Folder last imported from into a session (where choosing the next source starts).
    pub import_source: Option<PathBuf>,
    pub import_options: crate::import::ImportOptions,
    /// Image to select once its folder or session is shown after starting (the last one).
    pub(crate) restore_image: Option<PathBuf>,
    /// Snapshot being renamed in the history tab, with the text typed so far.
    pub snapshot_rename: Option<(usize, String)>,
    /// `SILBERKORN_LOUPE=x,y`: loupe shown at this relative position (screenshots).
    pub debug_loupe: Option<Vec2>,
    /// Last template of the rename dialog.
    pub rename_template: String,

    // output
    pub recipes: Vec<ExportRecipe>,
    pub selected_recipe: usize,
    /// The selected recipe's card is open in the Ausgabe tab.
    pub recipe_open: bool,
    /// The Ausgabe tab shows the print page ("Druck") instead of the file page.
    pub output_print: bool,
    pub export_progress: Option<(usize, usize)>,
    /// Cancels the running export.
    pub export_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Closing was requested while work was running; the user is asked first.
    pub quit_asked: bool,
    quit_confirmed: bool,
    pub export_log: Vec<String>,

    pub status: String,
    /// The last error and when it came (see `report_error`): red in the status bar, and kept
    /// visible for a while even when another message follows.
    pub last_error: Option<(String, Instant)>,
    /// Exports that failed in the running export.
    pub export_errors: usize,
    pub updates: crate::update::Updates,
    pub hot_folder: crate::hot_folder::HotFolder,
    pub(crate) card_watch: crate::card_watch::CardWatch,
    pub show_filmstrip: bool,
    /// Thumbnail size (long edge) in the grid.
    pub grid_thumb: f32,
    /// Columns of the grid as last drawn (for the up/down keys).
    pub grid_cols: usize,
    /// Command palette (Ctrl+K).
    pub palette: crate::palette::Palette,
    /// Minimap of the whole image while zoomed in.
    pub show_navigator: bool,
    /// What the image is shown on.
    pub viewer_background: ViewerBackground,
    /// Information about the picture over it.
    pub info_overlay: InfoOverlay,
    /// Histogram, waveform or vectorscope.
    pub scope_view: crate::scopes::ScopeView,
    /// The waveform or vectorscope drawn from this displayed image.
    pub(crate) scope_texture: Option<(Arc<egui::ColorImage>, crate::scopes::ScopeView, TextureHandle)>,
    pub side_column: crate::side_column::SideColumn,
    /// The edge of the viewer with the bar under the tools (see `crop::image_bar`).
    pub bar_dock: crate::crop::BarDock,
    /// The right column is shown this frame.
    pub side_column_shown: bool,
    /// Viewer area of the last frame (decides whether the right column fits).
    pub viewer_rect: Option<egui::Rect>,
    /// Viewport and image rectangle of the last frame (for the navigator in the right column).
    pub view_geometry: Option<(egui::Rect, egui::Rect)>,
    /// Reduction of the whole-image draft and of the view draft, fixed while a control is dragged.
    pub(crate) drag_draft_level: Option<usize>,
    pub(crate) drag_view_level: Option<usize>,
    /// Rendered while the mouse was down (perhaps without reduction): render once more after release.
    pub(crate) drag_rendered: bool,
    /// What the brush painted since the last rendering was requested (see [`App::note_painted`]).
    pub(crate) painted: Option<Painted>,
    /// The stroke point before the last one (screen), for [`App::note_painted`].
    pub(crate) paint_prev: Option<egui::Pos2>,
    /// Edit version of the last rendering requested that leaves the whole image at full
    /// preview resolution in `texture` (a whole rendering, or a part on top of one): parts
    /// painted after it can be rendered alone.
    whole_sent: Option<u64>,
    pub guides: crate::guides::Guides,
    /// Distraction-free full screen: only the image.
    pub fullscreen: bool,
    /// The "Esc / F11" hint in full screen is shown until then.
    pub(crate) fullscreen_hint_until: Option<Instant>,
    /// How to bring back a window that was maximized before full screen.
    restore: Option<Restore>,
    /// Windows: maximize again once winit has left full screen (see `window_placement`).
    pending_maximize: Option<crate::window_placement::NormalRect>,
    /// Native handle of the app window (Windows), for `window_placement`.
    pub(crate) native_window: Option<isize>,
    /// The window manager's animations are off for a full screen switch (back on afterwards).
    animations_off: bool,
    /// Switching full screen: the window passes through several sizes, so only black is shown
    /// until it has settled; then the image fades in from this time.
    pub(crate) screen_transition: Option<ScreenTransition>,
    pub(crate) fade_in_from: Option<Instant>,
    /// Shows the image as the selected export recipe writes it.
    pub proof_view: bool,
    pub(crate) proof: Option<ProofView>,
    /// (generation, edit version, recipe key) of the last proof request.
    proof_requested: Option<(u64, u64, u64)>,
    /// Recent proofs, newest last: back on an image (or undone to a state) they are shown again
    /// without computing them anew.
    proof_cache: Vec<ProofView>,
    proof_key_cache: std::cell::RefCell<ProofKeyCache>,
    pub help: crate::help::HelpView,
    pub tour: crate::tour::TourState,
    pub show_licenses: bool,
    pub shortcut_editor: crate::shortcut_editor::ShortcutEditor,
    /// Start screen (also the "about" dialog).
    /// A deletion that can't be undone, waiting for confirmation (see `deletion`).
    pub pending_deletion: Option<crate::deletion::Deletion>,
    pub splash: Option<crate::splash::Splash>,
    pub(crate) window_title: String,
    /// Zoom of the viewer relative to the full sensor resolution, for the status bar.
    pub zoom_pct: Option<f32>,
    /// The same when fitted to the viewer: where the zoom slider starts.
    pub(crate) zoom_fit_pct: Option<f32>,
    /// Physical pixels per UI point (Windows display scaling), for true 100 % viewing.
    pub(crate) pixels_per_point: f32,
    /// Window size and scale as last written to the log, and a newer state waiting to settle.
    logged_geometry: (String, Option<(String, Instant)>),
    /// Clicks compared with Windows since the window last changed (see `check_click`).
    clicks_checked: u32,
    /// Saved after the window's graphics device was lost, before the restart (see `guard`).
    saved_for_restart: bool,
    /// When the frames that ended in a panic happened (see `ui`).
    frame_panics: Vec<Instant>,
    /// Largest texture side the GPU takes: a view rendering must fit into one texture.
    pub(crate) max_texture_side: usize,
    /// Debug aid: `SILBERKORN_SCREENSHOT=<file.png>` saves a screenshot once the first image is shown, then quits.
    screenshot: Option<(PathBuf, Option<f64>)>,
    /// The viewer in a window of its own (see `viewer_window.rs`).
    pub viewer_window: crate::viewer_window::ViewerWindow,
    /// The viewer window has been created (its full screen state is only set on creation).
    pub(crate) viewer_window_shown: bool,
    /// The monitors in points, read when the viewer window opens (empty if unknown).
    pub(crate) monitors: Vec<egui::Rect>,
    /// A mouse button is held in the viewer window (as of its last frame).
    pub(crate) viewer_pointer_down: bool,
    /// The viewer window was moved or resized at this time (saved once it rests).
    pub(crate) viewer_window_moved: Option<Instant>,
    pub softproof: crate::softproof::SoftProofState,
    pub print: crate::print_preview::PrintPreviewState,
    /// Background jobs creating files (see `jobs.rs`).
    pub jobs: Vec<crate::jobs::RunningJob>,
    /// A created file to select once it is listed.
    pub(crate) select_when_listed: Option<PathBuf>,
    pub merge_dialog: Option<crate::merge::MergeDialog>,
    pub hdr_options: sk_core::hdr::HdrOptions,
    pub long_exposure_options: sk_core::long_exposure::LongExposureOptions,
    pub pano_options: sk_core::panorama::PanoramaOptions,
    /// Model downloads and what waits for them (see `ai_models`).
    pub ai_downloads: crate::ai_models::AiDownloads,
    /// Background jobs whose end is not reported in the status bar.
    pub quiet_jobs: Vec<String>,
    /// Images waiting for their Raw-Details and AI denoised data (by `AiProduct`).
    pub ai_products: [crate::ai_products::ProductQueue; 2],
    /// Depth maps being computed (lens blur, depth masks).
    pub depth: crate::depth::DepthQueue,
    /// Content search of the library ("Bildinhalt", "Ähnliche finden").
    pub content: crate::content::ContentSearch,
}

/// Startup options (separate from `eframe` so that tests can construct the app).
pub struct AppOptions {
    pub start_folder: Option<PathBuf>,
    /// Session file or folder to open at startup (takes precedence over `start_folder`).
    pub session: Option<PathBuf>,
    pub catalog_path: PathBuf,
    /// Read/write `settings.json` (disabled in tests).
    pub persist_settings: bool,
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            start_folder: None,
            session: None,
            catalog_path: std::env::var_os("SILBERKORN_CATALOG").map(PathBuf::from).unwrap_or_else(catalog::default_catalog_path),
            persist_settings: true,
        }
    }
}

impl App {
    pub fn new(ctx: &egui::Context, opts: AppOptions) -> Self {
        crate::theme::install(ctx);
        // Later starts wake this window (see `single_instance`).
        crate::single_instance::set_context(ctx);
        let (settings, settings_error) = settings_path().filter(|_| opts.persist_settings).map_or((Settings::default(), None), |p| load_settings(&p));
        // Without an explicit folder, reopen the session that was open last time.
        sk_core::xmp::set_write_enabled(settings.write_xmp && opts.persist_settings);
        // Not in tests (one process, many apps): they set the look explicitly.
        // Never edited images start with the camera's look (not in tests, which compare renderings).
        sk_core::camera_look::set_for_new(opts.persist_settings);
        if opts.persist_settings {
            crate::commands::load_bindings(&settings.shortcuts);
        }
        sk_ai::runtime::set_gpu_enabled(settings.ai_gpu.unwrap_or(true));
        sk_ai::denoise::register();
        sk_ai::demosaic::register();
        sk_ai::depth::register();
        // The graphics card failed right after the last start (see `guard::mark_gpu_failed`).
        let gpu_failed = opts.persist_settings && crate::guard::take_gpu_fallback();
        sk_core::gpu::set_enabled(settings.develop_gpu.unwrap_or(true) && !gpu_failed);
        // Sets up the graphics card and compiles the shaders while the window opens.
        std::thread::spawn(sk_core::pipeline::prepare_gpu);
        sk_core::cache::set_user_cache_limit(settings.cache_limit_gb.map_or(0, |gb| gb << 30));
        // Keeps the per-user preview cache within its size limit (not in tests: it is the user's cache).
        if opts.persist_settings {
            std::thread::spawn(|| {
                let removed = sk_core::cache::trim_user_cache(sk_core::cache::user_cache_limit());
                if removed > 0 {
                    log::info!("Vorschau-Cache: {} MB alter Vorschauen entfernt", removed >> 20);
                }
            });
        }
        let session = opts.session.or_else(|| settings.last_session.clone().filter(|p| p.exists() && opts.start_folder.is_none()));
        let folder = opts
            .start_folder
            .or(settings.last_folder.filter(|p| p.is_dir()))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let catalog_path = opts.catalog_path;
        let (catalog, status) = match Catalog::open(&catalog_path) {
            Ok(c) => (Some(c), settings_error.unwrap_or_default()),
            Err(e) => (None, format!("Katalog nicht verfügbar: {e:#}")),
        };
        // The catalog keeps the settings of its images. Tests (one process, many apps) take in
        // only their own images.
        let scope = (!opts.persist_settings).then(|| catalog_path.parent().map(Path::to_path_buf)).flatten();
        let settings_store = match sk_core::catalog::CatalogStore::open(&catalog_path, scope) {
            Ok(s) => {
                let s = Arc::new(s);
                s.set_adopt(true);
                sk_core::sidecar::add_store(&(s.clone() as Arc<dyn sk_core::sidecar::Store>));
                Some(s)
            }
            Err(e) => {
                log::error!("Katalog nicht verfügbar: {e:#}");
                None
            }
        };
        // A backup of the catalog every week; the last five are kept (not in tests).
        if opts.persist_settings {
            let path = catalog_path.clone();
            std::thread::spawn(move || {
                let dir = sk_core::catalog::backup_dir(&path);
                match Catalog::open(&path).and_then(|c| c.backup(&dir, crate::settings_window::BACKUP_EVERY, crate::settings_window::BACKUP_KEEP)) {
                    Ok(Some(b)) => log::info!("Katalog gesichert: {}", b.display()),
                    Ok(None) => {}
                    Err(e) => log::warn!("Katalog-Sicherung fehlgeschlagen: {e:#}"),
                }
            });
        }
        let mut app = Self {
            workers: Workers::spawn(ctx.clone()),
            persist_settings: opts.persist_settings,
            catalog,
            global_catalog: catalog_path,
            settings_store,
            session: None,
            recent_sessions: settings.recent_sessions.into_iter().filter(|p| p.exists()).collect(),
            session_ui: SessionUi::default(),
            pending: None,
            lists: CatalogLists::default(),
            library_ui: LibraryUi::default(),
            styles: Vec::new(),
            film_looks: sk_core::styles::film_simulations(),
            style_preview: None,
            style_hovered: false,
            style_grid: Default::default(),
            snapshot_grid: Default::default(),
            style_list: settings.style_list,
            style_applied: None,
            include_subfolders: !settings.folder_only,
            lens_db: None,
            lens_db_downloading: false,
            lens_match: None,
            scope: Scope::All,
            filter: Filter::default(),
            sort: settings.sort,
            sort_desc: settings.sort_desc,
            show_navigator: !settings.hide_navigator,
            viewer_background: settings.viewer_background,
            info_overlay: settings.info_overlay,
            scope_view: settings.scope_view,
            scope_texture: None,
            side_column: settings.side_column,
            bar_dock: settings.bar_dock,
            side_column_shown: false,
            viewer_rect: None,
            view_geometry: None,
            drag_draft_level: None,
            drag_view_level: None,
            drag_rendered: false,
            painted: None,
            paint_prev: None,
            whole_sent: None,
            guides: settings.guides,
            folder: PathBuf::new(),
            catalog_folder: folder.clone(),
            folder_input: String::new(),
            subdirs: Vec::new(),
            entries: Vec::new(),
            visible: Vec::new(),
            selection: HashSet::new(),
            expanded_stacks: HashSet::new(),
            stack_sizes: HashMap::new(),
            auto_stack: None,
            thumbs: HashMap::new(),
            thumb_seen: HashMap::new(),
            thumb_requested: HashSet::new(),
            grid_view: false,
            index_progress: None,
            proxy_progress: None,
            current: None,
            loading: None,
            load_error: None,
            generation: 0,
            texture: None,
            shown_image: None,
            hover_rgb: None,
            hover_zone: None,
            texture_version: 0,
            texture_draft: false,
            view_size: None,
            view_magnified: false,
            placeholder: None,
            prepared: Vec::new(),
            relocations: 0,
            prefetched_for: 0,
            step_dir: 1,
            full_due: None,
            histogram: None,
            tab: Tab::Exposure,
            tab_shown: Tab::Exposure,
            curve_channel: CurveChannel::Rgb,
            levels_channel: CurveChannel::Rgb,
            levels_hist: Default::default(),
            color_band: 0,
            color_view: Default::default(),
            balance_view: Default::default(),
            color_zone: 0,
            color_pick: Default::default(),
            picking_wb: false,
            target_tool: None,
            target_grip: None,
            picking_skin: false,
            picking_focus: false,
            crop_tool: None,
            straighten_tool: None,
            slider_grid_until: 0.0,
            local_tool: None,
            local_drag: Default::default(),
            active_layer: None,
            renaming_layer: None,
            selected_gradient: None,
            brushes: settings.brushes.clone(),
            brushes_changed_at: None,
            remove_overlay: None,
            auto_guide: None,
            selected_spot: None,
            selected_removal: None,
            area_paint: Default::default(),
            area_paint_on: (None, None),
            stroke_paint: Default::default(),
            next_source: None,
            show_mask: false,
            mask_thumbs: HashMap::new(),
            peek_mask: false,
            rendered_mask_overlay: None,
            split_view: false,
            split_side: false,
            split_pos: 0.5,
            split_dragging: false,
            speed_message: None,
            zoom_blocked_until: 0.0,
            before_texture: None,
            before_key: None,
            before_detail: None,
            before_detail_requested: None,
            magic_tolerance: 0.3,
            object_session: None,
            spot_search: None,
            spot_cancel: None,
            spot_sensitivity: 0.5,
            remove_strokes: Vec::new(),
            remove_replaces: None,
            inpaint_busy: false,
            removal_progress: 0.0,
            settings: Default::default(),
            cache_limit_gb: settings.cache_limit_gb,
            storage_sizes: None,
            ai_busy: false,
            subject_prepared: None,
            subject_shown: None,
            subject_ahead: opts.persist_settings,
            tiles: Tiles::default(),
            tiles_requested: None,
            edited_at: Instant::now(),
            step_base: None,
            steps_ended: false,
            edit_version: 0,
            pointer_down: false,
            clip_warning: false,
            slider_view: None,
            show_before: false,
            tool_peek: None,
            tiles_stale_ok: false,
            kept_tiles: None,
            render_requested: false,
            undo: Vec::new(),
            undo_seq: Vec::new(),
            redo_seq: Vec::new(),
            next_seq: 0,
            extra_undo: Vec::new(),
            extra_redo: Vec::new(),
            batch_step: None,
            batch_result: false,
            auto_run: 0,
            scope_run: 0,
            folder_loading: false,
            look_run: 0,
            redo: Vec::new(),
            clipboard: None,
            copy_dialog: Default::default(),
            show_filmstrip: true,
            grid_thumb: settings.grid_thumb.unwrap_or(190.0).clamp(GRID_THUMB.0, GRID_THUMB.1),
            grid_cols: 1,
            palette: Default::default(),
            fullscreen: false,
            fullscreen_hint_until: None,
            restore: None,
            pending_maximize: None,
            native_window: None,
            animations_off: false,
            screen_transition: None,
            fade_in_from: None,
            proof_view: false,
            proof: None,
            proof_requested: None,
            proof_cache: Vec::new(),
            proof_key_cache: Default::default(),
            help: Default::default(),
            tour: Default::default(),
            show_licenses: false,
            shortcut_editor: Default::default(),
            // Debug screenshots should show the app, not the start screen.
            pending_deletion: None,
            splash: std::env::var_os("SILBERKORN_SCREENSHOT").is_none().then(crate::splash::Splash::startup),
            window_title: "Silberkorn".into(),
            zoom_pct: None,
            zoom_fit_pct: None,
            pixels_per_point: 1.0,
            logged_geometry: Default::default(),
            clicks_checked: 0,
            saved_for_restart: false,
            frame_panics: Vec::new(),
            // egui's assumption until the viewer is first shown.
            max_texture_side: 2048,
            sidecar_dirty: false,
            unsaved: HashMap::new(),
            keyword_input: String::new(),
            zoom: None,
            pan: Vec2::ZERO,
            scroll_to_primary: false,
            filmstrip_shown: false,
            compare_ref: None,
            multi_view: true,
            compare_textures: HashMap::new(),
            compare_requested: HashSet::new(),
            compare_details: HashMap::new(),
            details_requested: Vec::new(),
            compare_zoom: 1.0,
            compare_center: Vec2::splat(0.5),
            look_options: settings.look_options,
            look_refs: settings.look_refs.clone(),
            look_ref_state: HashMap::new(),
            look_similarity: None,
            look_similarity_asked: None,
            look_progress: None,
            look_cancel: None,
            look_mix: None,
            keystone_guide_mode: Default::default(),
            auto_options: settings.auto_options,
            auto_progress: None,
            auto_missed: 0,
            auto_failed: false,
            auto_cancel: None,
            auto_mix: None,
            confirm_delete_variant: None,
            rename: None,
            import: None,
            import_source: None,
            import_options: settings.import.clone(),
            restore_image: settings.last_image.clone(),
            snapshot_rename: None,
            debug_loupe: std::env::var("SILBERKORN_LOUPE").ok().and_then(|v| {
                let (x, y) = v.split_once(',')?;
                Some(Vec2::new(x.parse().ok()?, y.parse().ok()?))
            }),
            rename_template: settings.rename_template.clone(),
            focus_mask: false,
            focus_sensitivity: settings.focus_sensitivity.unwrap_or(50.0).clamp(0.0, 100.0),
            focus_maps: HashMap::new(),
            focus_pending: HashSet::new(),
            thumb_focus: HashMap::new(),
            thumb_focus_requested: HashSet::new(),
            focus_render_for: None,
            recipes: if !settings.recipes.is_empty() {
                settings.recipes
            } else {
                vec![settings.recipe.unwrap_or_default()]
            },
            selected_recipe: 0,
            recipe_open: true,
            output_print: false,
            export_progress: None,
            export_cancel: None,
            quit_asked: false,
            quit_confirmed: false,
            export_log: Vec::new(),
            updates: crate::update::Updates::new(settings.update_check_off, settings.update_last_check, settings.update_skipped.clone(), settings.update_announced.clone()),
            hot_folder: crate::hot_folder::HotFolder::new(settings.watch_folder, !settings.watch_no_open),
            // Not in tests and screenshots: a card in the reader would open the import there.
            card_watch: if opts.persist_settings && std::env::var_os("SILBERKORN_SCREENSHOT").is_none() {
                crate::card_watch::CardWatch::start(ctx)
            } else {
                crate::card_watch::CardWatch::off()
            },
            status,
            last_error: None,
            export_errors: 0,
            screenshot: std::env::var_os("SILBERKORN_SCREENSHOT").map(|p| (PathBuf::from(p), None)),
            viewer_window: crate::viewer_window::ViewerWindow {
                open: (settings.viewer_window.open && opts.persist_settings) || std::env::var_os("SILBERKORN_VIEWER_WINDOW").is_some(),
                ..settings.viewer_window
            },
            viewer_window_shown: false,
            monitors: Vec::new(),
            viewer_pointer_down: false,
            viewer_window_moved: None,
            softproof: crate::softproof::SoftProofState { settings: settings.softproof.clone(), ..Default::default() },
            print: crate::print_preview::PrintPreviewState { settings: settings.print.clone(), ..Default::default() },
            jobs: Vec::new(),
            select_when_listed: None,
            merge_dialog: None,
            hdr_options: settings.hdr_options,
            long_exposure_options: settings.long_exposure_options,
            pano_options: settings.pano_options,
            ai_downloads: Default::default(),
            quiet_jobs: Vec::new(),
            ai_products: Default::default(),
            depth: Default::default(),
            content: Default::default(),
        };
        app.reload_styles();
        if opts.persist_settings {
            app.workers.load_lens_db();
            app.preload_ai();
            app.start_update_check();
        }
        match session {
            Some(s) => {
                app.open_session(&s);
                if app.session.is_none() {
                    app.open_folder(folder);
                }
            }
            None => app.open_folder(folder),
        }
        if let Ok(tab) = std::env::var("SILBERKORN_TAB") {
            app.tab = Tab::ALL.into_iter().find(|t| t.title().to_lowercase().contains(&tab.to_lowercase())).unwrap_or(app.tab);
        }
        // With the viewer on its own window, the main window starts with the grid.
        app.grid_view = std::env::var_os("SILBERKORN_GRID").is_some() || app.viewer_window.open;
        // Screenshots: a search in the filter bar.
        if let Ok(t) = std::env::var("SILBERKORN_FILTER") {
            app.filter.text = t;
        }
        match std::env::var("SILBERKORN_DIALOG").as_deref() {
            Ok("shortcuts") => app.open_settings(crate::settings_window::Page::Shortcuts),
            Ok(d) if d.starts_with("settings") => {
                app.open_settings(crate::settings_window::Page::find(d.trim_start_matches("settings").trim_start_matches(':')).unwrap_or_default());
            }
            Ok("tutorials") => app.tour.dialog_open = true,
            Ok(d) if d.starts_with("hilfe") => app.open_help(d.strip_prefix("hilfe:").unwrap_or("erste-schritte")),
            Ok(d) if d.starts_with("tour:") => {
                if let Some(i) = crate::tour::TOURS.iter().position(|t| Some(t.id) == d.strip_prefix("tour:").map(|s| s.split('/').next().unwrap_or(s))) {
                    app.start_tour(i);
                    let step = d.split('/').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                    app.tour.running = Some((i, step));
                }
            }
            Ok("licenses") => app.show_licenses = true,
            Ok("about") => app.splash = Some(crate::splash::Splash::about()),
            Ok("gpu") => app.open_settings(crate::settings_window::Page::Gpu),
            Ok("storage") => app.open_settings(crate::settings_window::Page::Storage),
            Ok("update") => app.update_dialog_open(),
            // `calibrate` or `calibrate:<dpi>`.
            Ok(d) if d.starts_with("calibrate") => {
                app.print.calibrating = Some(d.trim_start_matches("calibrate").trim_start_matches(':').parse().unwrap_or(96.0) / 25.4);
            }
            Ok(d) if d.starts_with("palette") => app.palette.show_with(d.trim_start_matches("palette").trim_start_matches(':')),
            _ => {}
        }
        if gpu_failed {
            // Kept off until switched on again in the settings.
            app.save_settings();
            app.report_error("Grafikkarte beim letzten Start ausgefallen – Entwicklung jetzt auf dem Prozessor, einschalten in den Einstellungen unter „Grafikkarte“");
            crate::guard::take_previous_crash();
        } else if crate::guard::take_previous_crash() {
            let dir = sk_core::paths::data_dir();
            app.report_error(format!("Silberkorn wurde zuletzt unerwartet beendet – Hinweise in {}", dir.join("panic.log").display()));
        }
        app
    }

    /// Database file in use: the session's, or the catalog's.
    pub fn catalog_path(&self) -> PathBuf {
        self.session.as_ref().map_or_else(|| self.global_catalog.clone(), |s| s.file.clone())
    }

    pub fn save_settings(&self) {
        let Some(path) = settings_path().filter(|_| self.persist_settings) else { return };
        let s = Settings {
            last_folder: Some(self.catalog_folder.clone()),
            last_session: self.session.as_ref().map(|s| s.file.clone()),
            recent_sessions: self.recent_sessions.clone(),
            recipe: None,
            recipes: self.recipes.clone(),
            sort: self.sort,
            sort_desc: self.sort_desc,
            hide_navigator: !self.show_navigator,
            viewer_background: self.viewer_background,
            info_overlay: self.info_overlay,
            scope_view: self.scope_view,
            side_column: self.side_column,
            bar_dock: self.bar_dock,
            focus_sensitivity: Some(self.focus_sensitivity),
            guides: self.guides,
            rename_template: self.rename_template.clone(),
            last_image: self.primary_path().or_else(|| self.restore_image.clone()),
            write_xmp: sk_core::xmp::write_enabled(),
            viewer_window: self.viewer_window,
            softproof: self.softproof.settings.clone(),
            print: self.print.settings.clone(),
            hdr_options: self.hdr_options,
            long_exposure_options: self.long_exposure_options,
            pano_options: self.pano_options,
            auto_options: self.auto_options,
            look_options: self.look_options,
            look_refs: self.look_refs.clone(),
            ai_gpu: Some(sk_ai::runtime::gpu_enabled()),
            develop_gpu: Some(sk_core::gpu::enabled()),
            brushes: self.brushes.clone(),
            grid_thumb: Some(self.grid_thumb),
            shortcuts: crate::commands::saved_bindings(),
            style_list: self.style_list,
            folder_only: !self.include_subfolders,
            update_check_off: self.updates.auto_off,
            update_last_check: self.updates.last_check,
            update_skipped: self.updates.skipped.clone(),
            update_announced: self.updates.announced.clone(),
            watch_folder: self.hot_folder.on,
            watch_no_open: !self.hot_folder.open_new,
            cache_limit_gb: self.cache_limit_gb,
            import: self.import_options.clone(),
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&s) {
            if let Err(e) = sk_core::safe_file::write(&path, json) {
                log::warn!("{e:#}");
            }
        }
    }

    // ---------------------------------------------------------------- selection

    /// U: the divider view on or off (from side by side it switches to the divider).
    pub fn toggle_split(&mut self) {
        self.set_split((!self.split_view || self.split_side).then_some(false));
    }

    /// Umschalt+U: before and after side by side on or off.
    pub fn toggle_side_by_side(&mut self) {
        self.set_split((!self.split_view || !self.split_side).then_some(true));
    }

    /// `None`: off, `Some(side)`: divider or side by side.
    fn set_split(&mut self, mode: Option<bool>) {
        self.split_side = mode.unwrap_or(self.split_side);
        if self.split_view == mode.is_some() {
            return;
        }
        self.split_view = mode.is_some();
        self.split_dragging = false;
        self.show_before = false;
        self.before_key = None;
        self.before_detail = None;
        self.before_detail_requested = None;
        self.request_render();
    }

    /// Layer whose mask is shown as overlay: only while "Maske anzeigen" (M) is on.
    pub fn mask_overlay(&self) -> Option<usize> {
        if self.show_mask || self.peek_mask { self.active_layer } else { None }
    }

    /// Size of the shown image in the viewer's coordinates (preview pixels).
    pub fn image_size(&self) -> Option<Vec2> {
        self.view_size.or_else(|| self.texture.as_ref().map(|t| t.size_vec2()))
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Keeps the full-resolution tiles of the current rendering (see [`KeptTiles`]).
    pub(crate) fn keep_tiles(&mut self) {
        let Some(cur) = &self.current else { return };
        let current = self.tiles.version == self.edit_version && !self.tiles.textures.is_empty();
        let view = self.tiles.view.as_ref().filter(|v| v.version == self.edit_version && v.level == 1).map(|v| (v.region, v.texture.clone()));
        self.tiles.view_kept = view.is_some();
        self.kept_tiles = (current || view.is_some()).then(|| KeptTiles {
            generation: self.generation,
            adjustments: cur.adjustments.clone(),
            full_size: self.tiles.full_size,
            textures: if current { self.tiles.textures.clone() } else { HashMap::new() },
            view,
        });
    }

    /// Shows the kept tiles again as those of the current rendering, if nothing changed since
    /// (missing ones, and focus masks, are rendered as usual).
    pub(crate) fn restore_kept_tiles(&mut self) {
        let Some(k) = self.kept_tiles.take() else { return };
        if k.generation != self.generation || self.current.as_ref().is_none_or(|c| c.adjustments != k.adjustments) {
            return;
        }
        let version = self.edit_version;
        self.tiles.version = version;
        self.tiles.full_size = k.full_size;
        self.tiles.textures = k.textures;
        self.tiles.focus.clear();
        self.tiles.view = k.view.map(|(region, texture)| ViewTile { region, level: 1, version, texture, focus: None });
        self.tiles.view_kept = false;
        self.tiles_requested = None;
    }

    pub fn current_path(&self) -> Option<PathBuf> {
        self.current.as_ref().map(|c| c.meta.path.clone())
    }

    /// The image shown (or being loaded) in the viewer.
    pub fn primary_path(&self) -> Option<PathBuf> {
        self.loading.clone().or_else(|| self.current_path())
    }

    pub fn close_current(&mut self) {
        // Keystone lines the user moved are applied, as when another tool starts.
        self.end_viewer_tools();
        self.commit_and_save();
        self.current = None;
        self.loading = None;
        self.texture = None;
        self.shown_image = None;
        self.placeholder = None;
        self.histogram = None;
        // Paths may have changed (moved images, other folder).
        self.prepared.clear();
        self.workers.cancel_tiles();
        self.full_due = None;
        self.generation += 1;
    }

    /// Creates missing viewer previews in the background, starting at the current image.
    pub(crate) fn request_proxies(&self) {
        let order: Vec<PathBuf> = self.visible.iter().map(|&i| self.entries[i].path.clone()).collect();
        let start = self.primary_path().and_then(|p| order.iter().position(|q| *q == p)).unwrap_or(0);
        let mut paths = order[start..].to_vec();
        paths.extend_from_slice(&order[..start]);
        self.workers.proxies(paths, self.session_root());
    }

    fn session_root(&self) -> Option<PathBuf> {
        self.session.as_ref().map(|s| s.root.clone())
    }

    /// Keeps the current image in memory (with its rendering, if up to date), so that coming
    /// back to it is instant.
    fn stash_current(&mut self) {
        let Some(cur) = self.current.take() else { return };
        let plain = self.texture_version == self.edit_version
            && !self.texture_draft
            && self.style_preview.is_none()
            && !self.clip_warning
            && self.slider_view.is_none()
            && !self.show_before
            && self.crop_tool.is_none()
            && !self.softproof.on
            && self.mask_overlay().is_none();
        let texture = self.texture.take();
        let shown = self.shown_image.take();
        let rendered = texture.filter(|_| plain).zip(self.histogram.clone()).map(|(t, h)| (t, h, shown));
        // Its focus mask stays only if it belongs to this rendering.
        if self.focus_maps.get(&cur.meta.path).is_some_and(|m| !plain || m.version != Some(self.texture_version)) {
            self.focus_maps.remove(&cur.meta.path);
        }
        // The compare view shows this image as it is now.
        if self.compare_details.get(&cur.meta.path).is_some_and(|d| d.version != Some(self.edit_version)) {
            self.compare_details.remove(&cur.meta.path);
        }
        match &rendered {
            Some((t, ..)) => {
                self.compare_textures.insert(cur.meta.path.clone(), t.clone());
            }
            None => {
                self.compare_textures.remove(&cur.meta.path);
                self.compare_requested.remove(&cur.meta.path);
            }
        }
        self.remember(Ready { meta: cur.meta, preview: cur.preview, adjustments: cur.committed, rendered });
    }

    /// Drops compare renderings and focus maps of images that are neither shown nor kept in
    /// memory, so that browsing through many images doesn't pile up textures.
    pub(crate) fn prune_view_caches(&mut self) {
        const LIMIT: usize = crate::compare::MAX_CELLS + READY_MAX + 4;
        if self.compare_textures.len() <= LIMIT && self.focus_maps.len() <= LIMIT && self.compare_details.len() <= LIMIT {
            return;
        }
        let mut keep: HashSet<PathBuf> = self.prepared.iter().map(|r| r.meta.path.clone()).collect();
        keep.extend(self.compare_ref.iter().cloned());
        keep.extend(self.primary_path());
        keep.extend(self.selected_paths().into_iter().take(crate::compare::MAX_CELLS));
        self.compare_textures.retain(|p, _| keep.contains(p));
        self.focus_maps.retain(|p, _| keep.contains(p));
        self.compare_details.retain(|p, _| keep.contains(p));
    }

    fn remember(&mut self, ready: Ready) {
        self.prepared.retain(|r| r.meta.path != ready.meta.path);
        self.prepared.push(ready);
        if self.prepared.len() > READY_MAX {
            self.prepared.remove(0);
        }
    }

    /// Shows a loaded image. `rendered` is used if it was made with the saved adjustments.
    fn install(&mut self, meta: Arc<RawMeta>, preview: Arc<LinearImage>, rendered: Option<(Adjustments, Rendering)>) {
        let (sc, unreadable) = match sidecar::try_load(&meta.path) {
            Ok(sc) => (sc, None),
            Err(e) => {
                let e = format!("{e:#}");
                self.report_error(format!("Einstellungen nicht lesbar, Änderungen werden nicht gespeichert: {e}"));
                (sidecar::load(&meta.path), Some(e))
            }
        };
        // Settings that couldn't be saved win over the file (and are tried again).
        if self.unsaved.contains_key(&meta.path) {
            self.sidecar_dirty = true;
        }
        let mut sc = self.with_unsaved(&meta.path, sc);
        // The camera's look for a new image (usually fitted ahead while prefetching).
        let looked = unreadable.is_none()
            && match sk_core::camera_look::apply_if_wanted(&meta, &preview, &sc.adjustments, sk_core::camera_look::for_new()) {
                Some(adj) => {
                    sc.adjustments = adj;
                    true
                }
                None => false,
            };
        // Rounded to slider precision so that displaying it never counts as an edit.
        let (k, t) = meta.color.temp_tint_for_wb(meta.as_shot_wb);
        let as_shot_temp_tint = (k.round(), (t * 10.0).round() / 10.0);
        let rendered = rendered.filter(|(adj, ..)| *adj == sc.adjustments);
        // Layer ids for everything that can be restored, so that the active layer follows undo.
        sc.adjustments.assign_layer_ids();
        for s in &mut sc.snapshots {
            s.adjustments.assign_layer_ids();
        }
        self.loading = None;
        self.full_due = Some(Instant::now() + FULL_DELAY);
        self.tiles = Tiles::default();
        self.tiles_requested = None;
        self.workers.cancel_tiles();
        self.proof = None;
        self.proof_requested = None;
        self.crop_tool = None;
        self.straighten_tool = None;
        self.active_layer = None;
        self.selected_spot = None;
        self.selected_removal = None;
        self.before_texture = None;
        self.before_key = None;
        self.before_detail = None;
        self.before_detail_requested = None;
        self.local_drag = Default::default();
        self.snapshot_rename = None;
        // Areas painted for removal belong to the previous image.
        self.remove_strokes.clear();
        self.remove_replaces = None;
        self.remove_overlay = None;
        self.current = Some(Current {
            meta,
            preview,
            full: None,
            adjustments: sc.adjustments.clone(),
            committed: sc.adjustments,
            rating: sc.rating,
            color_label: sc.color_label,
            keywords: sc.keywords,
            snapshots: sc.snapshots,
            as_shot_temp_tint,
            unreadable,
        });
        // Not for an image of a folder only browsed: that would take it into the catalog (export
        // gives a never edited image the look by itself).
        let browsed = self.session.is_none() && self.catalog.as_ref().is_some_and(|c| !c.contains(&self.current.as_ref().expect("set").meta.path));
        if looked && !browsed {
            // Saved right away, so that export and thumbnails see it too.
            self.sidecar_dirty = true;
            self.commit_and_save();
        }
        // The prefetched rendering lacks the profile.
        let rendered = rendered.filter(|_| !self.auto_lens_profile());
        self.undo.clear();
        self.redo.clear();
        self.undo_seq.clear();
        self.redo_seq.clear();
        self.zoom = None;
        self.pan = Vec2::ZERO;
        // With the print preview, each image starts at its printed size (zooming stays possible).
        self.print.zoom = self.print.on;
        match rendered {
            Some((_, (texture, histogram, pixels))) if !self.clip_warning && self.slider_view.is_none() && !self.show_before && !self.split_view => {
                self.view_size = Some(texture.size_vec2());
                self.texture_draft = false;
                self.texture = Some(texture);
                self.texture_version = self.edit_version;
                self.histogram = Some(histogram);
                self.shown_image = pixels;
                self.placeholder = None;
                self.prefetch_neighbours();
            }
            other => {
                // Keep something on screen until the new rendering arrives.
                if let Some((_, (texture, ..))) = other {
                    self.placeholder = Some(texture);
                }
                self.texture = None;
                self.shown_image = None;
                self.view_size = None;
                self.request_render();
            }
        }
    }

    /// Loads and renders the images next to the current one in the background, in the
    /// direction the user is moving.
    fn prefetch_neighbours(&mut self) {
        if self.prefetched_for == self.generation {
            return;
        }
        self.prefetched_for = self.generation;
        let Some(path) = self.current_path() else { return };
        let Some(pos) = self.visible.iter().position(|&i| self.entries[i].path == path) else { return };
        let d = if self.step_dir < 0 { -1 } else { 1 };
        let paths: Vec<PathBuf> = [d, 2 * d, -d]
            .into_iter()
            .filter_map(|off| self.visible.get(pos.checked_add_signed(off)?))
            .map(|&i| self.entries[i].path.clone())
            .filter(|p| !self.prepared.iter().any(|r| r.meta.path == *p && r.rendered.is_some()))
            .collect();
        self.workers.prefetch(paths, self.session_root(), self.relocations);
    }

    /// Starts decoding the full resolution once its time has come (see [`FULL_DELAY`]).
    fn load_full_when_due(&mut self, ctx: &egui::Context) {
        let Some(due) = self.full_due else { return };
        let now = Instant::now();
        if now < due {
            ctx.request_repaint_after(due - now);
            return;
        }
        self.full_due = None;
        if let Some(cur) = &self.current {
            self.workers.load_full(self.generation, cur.meta.path.clone());
        }
    }

    /// Rendering of a recently viewed or prefetched image, if still valid.
    /// Edit version of the rendering on screen.
    pub(crate) fn texture_version_shown(&self) -> u64 {
        self.texture_version
    }

    /// Forgets an image kept in memory (its settings were changed elsewhere).
    pub(crate) fn forget_prepared(&mut self, path: &std::path::Path) {
        self.prepared.retain(|r| r.meta.path != path);
    }

    pub(crate) fn prepared_texture(&self, path: &std::path::Path) -> Option<&TextureHandle> {
        self.prepared.iter().find(|r| r.meta.path == path).and_then(|r| r.rendered.as_ref()).map(|(t, ..)| t)
    }

    #[cfg(test)]
    pub(crate) fn texture_version_for_test(&self) -> u64 {
        self.texture_version
    }

    /// Is this image in memory, ready to be shown with its rendering?
    #[cfg(test)]
    pub(crate) fn is_prepared(&self, path: &std::path::Path) -> bool {
        self.prepared.iter().any(|r| r.meta.path == path && r.rendered.is_some())
    }

    pub fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand as Cmd;
        self.fullscreen = !self.fullscreen;
        // On Windows a window that is still maximized keeps its client area to the work area
        // (screen minus taskbar), which left a black band at the bottom: leave maximized first,
        // where possible straight to the monitor size (no visible detour via the normal size).
        // `Decorations(false)` makes egui-winit drop the drop shadow of the undecorated window in
        // full screen (its 1 px frame offset) and restore it afterwards.
        if self.fullscreen {
            self.restore = None;
            if ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
                self.window_animations(false);
                self.restore = Some(match self.native_window.and_then(crate::window_placement::leave_maximized_to_monitor) {
                    Some(normal) => Restore::Placement(normal),
                    None => {
                        ctx.send_viewport_cmd(Cmd::Maximized(false));
                        Restore::Maximize
                    }
                });
            }
            ctx.send_viewport_cmd(Cmd::Fullscreen(true));
            ctx.send_viewport_cmd(Cmd::Decorations(false));
        } else {
            ctx.send_viewport_cmd(Cmd::Fullscreen(false));
            ctx.send_viewport_cmd(Cmd::Decorations(false));
            match self.restore.take() {
                Some(Restore::Maximize) => ctx.send_viewport_cmd(Cmd::Maximized(true)),
                Some(Restore::Placement(normal)) => self.pending_maximize = Some(normal),
                None => {}
            }
        }
        self.fullscreen_hint_until = self.fullscreen.then(|| Instant::now() + Duration::from_millis(2500));
        let initial = ctx.input(|i| i.viewport_rect());
        self.screen_transition = Some(ScreenTransition { started: Instant::now(), initial, last: None, stable_frames: 0 });
        self.fade_in_from = None;
    }

    /// Windows: maximizes again once winit has left full screen (doing it earlier would be
    /// undone by winit restoring the window from full screen).
    fn finish_leaving_fullscreen(&mut self, ctx: &egui::Context) {
        let Some(normal) = self.pending_maximize else { return };
        if ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) {
            return;
        }
        self.pending_maximize = None;
        if let Some(hwnd) = self.native_window {
            // Without the maximize animation (a zoom from the full screen size).
            self.window_animations(false);
            crate::window_placement::maximize_again(hwnd, normal);
        }
    }

    fn window_animations(&mut self, enabled: bool) {
        if let Some(hwnd) = self.native_window {
            crate::window_placement::set_animations(hwnd, enabled);
            self.animations_off = !enabled;
        }
    }

    /// Writes window size and scale to the log once they have rested for a moment after a change
    /// (for clicks landing beside their target on some machines; not every step of a resize).
    /// Under Windows also its own size of the window: if the app draws for another size, Windows
    /// stretches the picture and clicks land beside their target, a warning says so.
    fn log_geometry(&mut self, ctx: &egui::Context) {
        let area = ctx.content_rect().size();
        let facts = self.native_window.and_then(crate::window_probe::window);
        let (now, app_px) = ctx.input(|i| {
            let v = i.viewport();
            let size = |r: Option<egui::Rect>| r.map_or("?".into(), |r| format!("{:.0}×{:.0}", r.width(), r.height()));
            let text = format!(
                "Fenster: Skalierung {:.3} (System {:?}), Fläche {:.0}×{:.0}, innen {}, außen {}, Monitor {:?}, maximiert {:?}",
                i.pixels_per_point,
                v.native_pixels_per_point,
                area.x,
                area.y,
                size(v.inner_rect),
                size(v.outer_rect),
                v.monitor_size,
                v.maximized,
            );
            (text, v.inner_rect.map(|r| [r.width() * i.pixels_per_point, r.height() * i.pixels_per_point]))
        });
        let now = match &facts {
            Some(f) => format!("{now} (in Punkten); Windows: {}×{} px, {} dpi, {}", f.client[0], f.client[1], f.dpi, f.awareness),
            None => format!("{now} (in Punkten)"),
        };
        let (logged, pending) = &mut self.logged_geometry;
        if now == *logged {
            *pending = None;
        } else if pending.as_ref().is_none_or(|(p, _)| *p != now) {
            *pending = Some((now, Instant::now()));
            ctx.request_repaint_after(Duration::from_millis(600));
        } else if pending.as_ref().is_some_and(|(_, since)| since.elapsed() >= Duration::from_millis(500)) {
            *logged = pending.take().unwrap().0;
            log::info!("{logged}");
            self.clicks_checked = 0;
            if let (Some(f), Some(app)) = (&facts, app_px)
                && (0..2).any(|k| (f.client[k] as f32 - app[k]).abs() > 2.0)
            {
                log::warn!(
                    "Fenstergröße weicht ab: die App zeichnet für {:.0}×{:.0} px, Windows zeigt {}×{} px – das Bild wird gestreckt, Klicks liegen daneben",
                    app[0],
                    app[1],
                    f.client[0],
                    f.client[1]
                );
            }
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// Compares where a click lands for the app with where Windows has the mouse (physical
    /// pixels in the window). Logged for the first click after each window change, and up to a
    /// few clicks that differ (a fast moving mouse may differ by a little on a slow machine).
    fn check_click(&mut self, ctx: &egui::Context) {
        const DIFFERING: u32 = 5;
        if self.clicks_checked > DIFFERING {
            return;
        }
        let Some(hwnd) = self.native_window else { return };
        let Some((pos, ppp)) = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::PointerButton { pos, pressed: true, .. } => Some((*pos, i.pixels_per_point)),
                _ => None,
            })
        }) else {
            return;
        };
        let Some(win) = crate::window_probe::cursor(hwnd) else { return };
        let app = [pos.x * ppp, pos.y * ppp];
        let off = [win[0] as f32 - app[0], win[1] as f32 - app[1]];
        let differs = off[0].abs() > 3.0 || off[1].abs() > 3.0;
        if self.clicks_checked == 0 || differs {
            let text = format!("Klick: App bei {:.0}, {:.0} px, Windows bei {}, {} px", app[0], app[1], win[0], win[1]);
            if differs {
                log::warn!("{text} – Abstand {:.0}, {:.0} px", off[0], off[1]);
            } else {
                log::info!("{text}");
            }
            self.clicks_checked += 1;
        }
    }

    /// Animations back on once a full screen switch has completely settled.
    fn restore_window_animations(&mut self) {
        if self.animations_off && self.screen_transition.is_none() && self.pending_maximize.is_none() {
            self.window_animations(true);
        }
    }

    /// While the window switches to or from full screen: true until it has settled (the
    /// window manager reports the new state, the size has changed and then stays the same for
    /// a few frames).
    pub(crate) fn screen_switching(&mut self, ctx: &egui::Context) -> bool {
        let Some(t) = &mut self.screen_transition else { return false };
        let (reported, rect) = ctx.input(|i| (i.viewport().fullscreen.unwrap_or(false), i.viewport_rect()));
        if t.last == Some(rect) {
            t.stable_frames += 1;
        } else {
            (t.last, t.stable_frames) = (Some(rect), 0);
        }
        let settled = reported == self.fullscreen && rect != t.initial && t.stable_frames >= SETTLED_FRAMES;
        if settled || t.started.elapsed() > TRANSITION_MAX {
            self.screen_transition = None;
            self.fade_in_from = Some(Instant::now());
            return false;
        }
        ctx.request_repaint();
        true
    }

    /// Fades the freshly laid out window in from black after a full screen switch.
    fn fade_in(&mut self, ctx: &egui::Context) {
        let Some(from) = self.fade_in_from else { return };
        let t = from.elapsed().as_secs_f32() / FADE_IN.as_secs_f32();
        if t >= 1.0 {
            self.fade_in_from = None;
            return;
        }
        let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::new("fade in"));
        ctx.layer_painter(layer).rect_filled(ctx.content_rect(), 0.0, egui::Color32::from_black_alpha(((1.0 - t) * 255.0) as u8));
        ctx.request_repaint();
    }

    pub fn toggle_proof(&mut self) {
        self.proof_view = !self.proof_view;
    }

    /// Identifies the settings of the selected recipe (a changed recipe needs a new proof).
    pub(crate) fn proof_key(&self) -> Option<u64> {
        let recipe = self.recipes.get(self.selected_recipe)?;
        let gamut = self.softproof.settings.gamut_warning;
        let mut c = self.proof_key_cache.borrow_mut();
        let same = c.recipe.as_ref() == Some(recipe) && c.gamut == gamut;
        if same && c.checked.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return c.key;
        }
        // A logo replaced under the same name changes the proof as well.
        let stamp = recipe.watermark.file_stamp();
        if !same || stamp != c.stamp {
            c.key = serde_json::to_string(recipe).ok().map(|json| sk_core::cache::fnv1a(format!("{json}|{stamp:?}|{gamut}").as_bytes()));
            (c.recipe, c.gamut, c.stamp) = (Some(recipe.clone()), gamut, stamp);
        }
        c.checked = Some(Instant::now());
        c.key
    }

    /// The current image and a hash of its settings, to find a proof of it again.
    fn proof_state(&self) -> Option<(PathBuf, u64)> {
        let path = self.current_path()?;
        let json = serde_json::to_string(&self.current.as_ref()?.adjustments).ok()?;
        Some((path, sk_core::cache::fnv1a(json.as_bytes())))
    }

    /// Requests a proof of the current state when the proof view is on.
    pub(crate) fn update_proof(&mut self, ctx: &egui::Context) {
        if !self.proof_view || self.pointer_down || self.style_preview.is_some() {
            return;
        }
        let Some(cur) = &self.current else { return };
        let Some(full) = cur.full.clone() else {
            self.want_full_now();
            return;
        };
        let (Some(key), Some(recipe)) = (self.proof_key(), self.recipes.get(self.selected_recipe)) else { return };
        let want = (self.generation, self.edit_version, key);
        if self.proof_requested == Some(want) {
            return;
        }
        self.proof_requested = Some(want);
        let state = self.proof_state();
        if let Some(p) = self.proof_cache.iter().rev().find(|p| p.key == key && p.state.is_some() && p.state == state) {
            self.proof = Some(ProofView { version: self.edit_version, ..p.clone() });
            return;
        }
        self.workers.proof(crate::workers::ProofJob {
            generation: self.generation,
            version: self.edit_version,
            key,
            meta: cur.meta.clone(),
            full,
            adjustments: cur.adjustments.clone(),
            recipe: recipe.clone(),
            gamut_warning: self.softproof.settings.gamut_warning,
            max_texture_side: ctx.input(|i| i.max_texture_side),
        });
    }

    /// Shows the current image with these adjustments while a style, a step of the history or a
    /// snapshot is hovered (back to the real ones when the mouse leaves, see `finish_frame`).
    pub(crate) fn preview_style(&mut self, adjustments: Adjustments) {
        self.style_hovered = true;
        if self.style_preview.as_ref() != Some(&adjustments) {
            self.style_preview = Some(adjustments);
            self.request_render();
        }
    }

    /// Requests the full resolution right away (the user zooms in).
    pub(crate) fn want_full_now(&mut self) {
        if let Some(due) = &mut self.full_due {
            *due = Instant::now();
        }
    }

    pub fn select_path(&mut self, path: &PathBuf, mods: Modifiers) {
        if mods.command {
            if !self.selection.remove(path) {
                self.selection.insert(path.clone());
            }
            return;
        }
        if mods.shift
            && let Some(anchor) = self.primary_path()
        {
            let order: Vec<&PathBuf> = self.visible.iter().map(|&i| &self.entries[i].path).collect();
            if let (Some(a), Some(b)) = (order.iter().position(|p| **p == anchor), order.iter().position(|p| *p == path)) {
                let range: Vec<PathBuf> = order[a.min(b)..=a.max(b)].iter().map(|p| (*p).clone()).collect();
                self.selection.extend(range);
            }
            return;
        }
        self.selection = HashSet::from([path.clone()]);
        self.make_primary(path);
    }

    /// Shows this image in the viewer (for editing) without changing the selection.
    pub fn make_primary(&mut self, path: &PathBuf) {
        if self.primary_path().as_ref() != Some(path) {
            self.workers.touch();
            // Every tool in the viewer ends with the image, as when another tool starts: moved
            // keystone lines and the crop are applied to this image, not dropped.
            self.end_viewer_tools();
            self.commit_and_save();
            self.stash_current();
            self.workers.cancel_tiles();
            self.generation += 1;
            self.load_error = None;
            self.picking_wb = false;
            self.picking_skin = false;
            self.picking_focus = false;
            self.target_tool = None;
            self.next_source = None;
            self.library_ui.new_style_tools = None;
            self.full_due = None;
            match self.prepared.iter().position(|r| r.meta.path == *path).map(|i| self.prepared.remove(i)) {
                Some(r) => {
                    let rendered = r.rendered.map(|rendering| (r.adjustments, rendering));
                    self.install(r.meta, r.preview, rendered);
                }
                None => {
                    // Show the thumbnail right away, then the cached preview, then the real thing.
                    self.placeholder = self.thumbs.get(path).cloned();
                    self.texture = None;
                    self.shown_image = None;
                    self.loading = Some(path.clone());
                    self.workers.quick(self.generation, path.clone(), self.session_root());
                    self.workers.load(self.generation, path.clone());
                }
            }
        }
    }

    /// `delta` images further. With `extend` (Shift), the images passed are added to the
    /// selection instead of replacing it.
    pub fn step(&mut self, delta: isize, extend: bool) {
        if self.visible.is_empty() {
            return;
        }
        // In the print bar the arrows turn the pages of the print, the selection stays.
        if self.print.bar && !extend && self.print_pages().1 > 1 {
            return self.print_page_step(delta);
        }
        let primary = self.primary_path();
        let pos = self.visible.iter().position(|&i| Some(&self.entries[i].path) == primary.as_ref()).unwrap_or(0);
        let next = (pos as isize + delta).clamp(0, self.visible.len() as isize - 1) as usize;
        let path = self.entries[self.visible[next]].path.clone();
        self.step_dir = delta.signum();
        self.scroll_to_primary = true;
        if extend {
            let passed: Vec<PathBuf> = self.visible[pos.min(next)..=pos.max(next)].iter().map(|&i| self.entries[i].path.clone()).collect();
            self.selection.extend(passed);
            self.make_primary(&path);
        } else {
            self.select_path(&path, Modifiers::NONE);
        }
    }

    /// One row up or down in the grid. Above the first row nothing happens; below the last full
    /// column the last image of the next row is taken, as in file managers.
    pub fn step_row(&mut self, dir: isize, extend: bool) {
        if self.visible.is_empty() {
            return;
        }
        let cols = self.grid_cols.max(1) as isize;
        let primary = self.primary_path();
        let pos = self.visible.iter().position(|&i| Some(&self.entries[i].path) == primary.as_ref()).unwrap_or(0) as isize;
        let last = self.visible.len() as isize - 1;
        let target = pos + dir * cols;
        let target = if target > last && last / cols > pos / cols { last } else { target };
        if (0..=last).contains(&target) && target != pos {
            self.step(target - pos, extend);
        }
    }

    // ---------------------------------------------------------------- editing

    /// The adjustments of the current image as the viewer shows them: without the tool left out
    /// while Shift is held on its reset button.
    pub(crate) fn shown_adjustments(&self) -> Adjustments {
        let Some(cur) = &self.current else { return Adjustments::default() };
        let mut adjustments = cur.adjustments.clone();
        if let Some(tool) = self.tool_peek.filter(|t| !adjustments.hidden.contains(t)) {
            adjustments.hidden.push(tool);
        }
        adjustments
    }

    pub fn request_render(&mut self) {
        self.tiles_stale_ok = false;
        self.render_requested = true;
        self.edit_version += 1;
        self.edited_at = Instant::now();
    }

    /// What later starts of Silberkorn handed over (see `single_instance`): their folder or
    /// session is opened here, and the window comes to the front.
    fn take_later_starts(&mut self, ctx: &egui::Context) {
        for request in crate::single_instance::take_requests() {
            match request {
                Some(p) if sk_core::session::is_session_file(&p) || (p.is_dir() && sk_core::session::find_session_file(&p).is_some()) => self.open_session(&p),
                Some(p) if p.is_dir() => self.open_folder(p),
                Some(p) => self.status = format!("Nicht geöffnet: {} (weder Ordner noch Session)", p.display()),
                None => {}
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    /// Shows what a slider held with Alt does instead of the image (`None`: the image again);
    /// each tab sets it from its sliders every frame.
    pub(crate) fn set_slider_view(&mut self, view: Option<sk_core::pipeline::SliderView>) {
        if view != self.slider_view {
            self.slider_view = view;
            self.request_render();
        }
    }

    /// Pushes finished edits to the undo stack and writes the sidecar.
    pub fn commit_and_save(&mut self) {
        self.step_base = None;
        let Some(cur) = self.current.as_mut() else { return };
        // New and pasted layers.
        cur.adjustments.assign_layer_ids();
        if cur.adjustments != cur.committed {
            self.undo.push(std::mem::replace(&mut cur.committed, cur.adjustments.clone()));
            self.next_seq += 1;
            self.undo_seq.push(self.next_seq);
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
                self.undo_seq.remove(0);
            }
            self.redo.clear();
            self.redo_seq.clear();
            self.extra_redo.clear();
            self.sidecar_dirty = true;
        }
        if self.sidecar_dirty
            && let Some(e) = &cur.unreadable
        {
            self.sidecar_dirty = false;
            // (As `report_error`, field by field: `cur` is still borrowed.)
            self.status = format!("Nicht gespeichert, die Einstellungen waren beim Öffnen nicht lesbar: {e}");
            self.last_error = Some((self.status.clone(), Instant::now()));
        }
        if self.sidecar_dirty {
            self.sidecar_dirty = false;
            let sc = Sidecar {
                rating: cur.rating,
                color_label: cur.color_label,
                keywords: cur.keywords.clone(),
                adjustments: cur.committed.clone(),
                ..Default::default()
            };
            let path = cur.meta.path.clone();
            self.save_sidecar(&path, &sc);
        }
    }

    /// `sc` with the settings of `path` that couldn't be saved yet: they win over the file.
    pub(crate) fn with_unsaved(&self, path: &Path, sc: Sidecar) -> Sidecar {
        with_unsaved(self.unsaved.get(path), sc)
    }

    /// Settings of an image for changing them: an error if its sidecar can't be read (saving
    /// would replace it with defaults).
    pub(crate) fn sidecar_for_update(&self, path: &Path) -> anyhow::Result<Sidecar> {
        Ok(self.with_unsaved(path, sidecar::try_load(path)?))
    }

    /// Writes the sidecar of an image and syncs the catalog; settings that can't be saved are
    /// kept in `unsaved` (and tried again when the image is opened).
    pub(crate) fn save_sidecar(&mut self, path: &Path, sc: &Sidecar) {
        let saved = sidecar::save(path, sc);
        self.saved_sidecar(path, sc, saved);
    }

    /// The bookkeeping of [`Self::save_sidecar`] after `sidecar::save` gave `saved`.
    pub(crate) fn saved_sidecar(&mut self, path: &Path, sc: &Sidecar, saved: anyhow::Result<()>) {
        match saved {
            Ok(()) => {
                self.unsaved.remove(path);
            }
            Err(e) => {
                self.report_error(format!("Speichern fehlgeschlagen: {e:#}"));
                self.unsaved.insert(path.to_path_buf(), sc.clone());
            }
        }
        if let Some(c) = &self.catalog {
            let _ = c.sync_sidecar(path, sc);
        }
    }

    /// One step back in the open image's history (see `undo` for Ctrl+Z).
    pub(crate) fn undo_image(&mut self) {
        self.commit_and_save();
        let active = self.active_layer_id();
        if self.move_image_step(true) {
            self.image_stepped(active);
        }
    }

    /// One step forward in the open image's history.
    pub(crate) fn redo_image(&mut self) {
        self.commit_and_save();
        let active = self.active_layer_id();
        if self.move_image_step(false) {
            self.image_stepped(active);
        }
    }

    /// Moves one step between the open image's undo and redo stacks, without saving
    /// (the caller has committed before). Whether there was a step.
    pub(crate) fn move_image_step(&mut self, back: bool) -> bool {
        let Some(cur) = self.current.as_mut() else { return false };
        let (from, from_seq, to, to_seq) = if back {
            (&mut self.undo, &mut self.undo_seq, &mut self.redo, &mut self.redo_seq)
        } else {
            (&mut self.redo, &mut self.redo_seq, &mut self.undo, &mut self.undo_seq)
        };
        let Some(step) = from.pop() else { return false };
        to_seq.push(from_seq.pop().unwrap_or(0));
        to.push(std::mem::replace(&mut cur.adjustments, step.clone()));
        cur.committed = step;
        self.sidecar_dirty = true;
        true
    }

    /// After undo/redo steps: the layers, the picture (the sidecar is saved by the next commit).
    pub(crate) fn image_stepped(&mut self, active: Option<u32>) {
        self.layers_replaced(active);
        self.request_render();
    }

    /// Sets the adjustments to a snapshot's.
    pub(crate) fn apply_snapshot(&mut self, adj: Adjustments) {
        self.commit_and_save();
        let active = self.active_layer_id();
        self.edit(|a| *a = adj);
        self.commit_and_save();
        self.layers_replaced(active);
    }

    pub(crate) fn active_layer_id(&self) -> Option<u32> {
        let cur = self.current.as_ref()?;
        cur.adjustments.layers.get(self.active_layer?).map(|l| l.id)
    }

    /// After the layers were replaced as a whole (undo, redo, snapshot), indices no longer mean
    /// the same layer: the active layer is found again by its id, other selections end.
    fn layers_replaced(&mut self, active: Option<u32>) {
        self.active_layer = active.and_then(|id| self.layer_index(id));
        self.selected_gradient = None;
        self.selected_spot = None;
        self.selected_removal = None;
        self.object_session = None;
        // A drag still under way (undo with the mouse held) must not go on with an old index.
        self.local_drag = Default::default();
    }

    pub fn edit(&mut self, f: impl FnOnce(&mut Adjustments)) {
        // Running key or wheel steps are an undo step of their own, not part of this change.
        if let Some((base, _)) = self.step_base.take() {
            self.end_steps_at(base);
            self.steps_ended = true;
        }
        if let Some(cur) = self.current.as_mut() {
            f(&mut cur.adjustments);
            self.request_render();
        }
    }

    /// The key or wheel steps up to `base` become an undo step of their own.
    fn end_steps_at(&mut self, base: Adjustments) {
        let Some(cur) = self.current.as_mut() else { return };
        if base != cur.committed {
            self.undo.push(std::mem::replace(&mut cur.committed, base));
            self.next_seq += 1;
            self.undo_seq.push(self.next_seq);
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
                self.undo_seq.remove(0);
            }
            self.redo.clear();
            self.redo_seq.clear();
            self.extra_redo.clear();
            self.sidecar_dirty = true;
        }
    }

    /// Renders the selected images with the latest process version (see
    /// `sk_core::params::PROCESS_LATEST`); their look may change slightly.
    pub(crate) fn update_process_version(&mut self) {
        let latest = sk_core::params::PROCESS_LATEST;
        let targets = self.selected_paths();
        let current = self.current.as_ref().map(|c| (c.meta.path.clone(), c.adjustments.process));
        let old = targets
            .iter()
            .filter(|p| match &current {
                Some((c, process)) if c == *p => *process < latest,
                _ => self.with_unsaved(p, sidecar::load(p)).adjustments.process < latest,
            })
            .cloned()
            .collect::<Vec<_>>();
        self.status.clear();
        self.set_adjustments_on(&old, |a| Adjustments { process: latest, ..a.clone() });
        if self.status.is_empty() {
            self.status = match old.len() {
                0 => format!("Alle ausgewählten Bilder nutzen schon Prozessversion {latest}"),
                n => format!("{} auf Prozessversion {latest} gehoben", crate::widgets::image_count(n)),
            };
        }
    }

    /// Export progress 0..1.
    pub fn export_fraction(&self) -> Option<f32> {
        let (done, total) = self.export_progress?;
        Some((done as f32 / total.max(1) as f32).min(1.0))
    }

    /// Shows an error: in the status bar, in red, and still for a while after the next message.
    pub fn report_error(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        log::warn!("{msg}");
        self.status = msg.clone();
        self.last_error = Some((msg, Instant::now()));
    }

    /// Why exporting is not possible right now (shown on the disabled export buttons).
    pub fn export_blocked_reason(&self) -> &'static str {
        if self.export_progress.is_some() {
            "Es läuft bereits ein Export"
        } else if !self.recipes.iter().any(|r| r.enabled) {
            "Kein Ausgaberezept aktiviert (Tab „Ausgabe“)"
        } else {
            "Kein Bild ausgewählt"
        }
    }

    /// The selected images with their settings as shown, for export and print (saved first).
    pub(crate) fn selection_for_output(&mut self) -> Vec<(PathBuf, Adjustments)> {
        self.commit_and_save();
        let current = self.current.as_ref().map(|c| (c.meta.path.clone(), c.committed.clone()));
        self.selected_paths()
            .into_iter()
            .map(|path| {
                let adj = match &current {
                    Some((p, a)) if *p == path => a.clone(),
                    // Settings that couldn't be saved yet are exported as shown.
                    _ => self.with_unsaved(&path, sidecar::load(&path)).adjustments,
                };
                (path, adj)
            })
            .collect()
    }

    pub fn export_selection(&mut self) {
        // One export at a time: a second would take over the first's progress and cancel switch,
        // and neither could be cancelled any more.
        if self.export_progress.is_some() {
            self.status = "Es läuft bereits ein Export – bitte warten oder abbrechen".into();
            return;
        }
        let items = self.selection_for_output();
        if items.is_empty() {
            return;
        }
        self.export_progress = Some((0, items.len()));
        self.export_errors = 0;
        self.status = format!("Exportiere {} …", crate::widgets::image_count(items.len()));
        self.save_settings();
        let mut recipes: Vec<ExportRecipe> = self.recipes.iter().filter(|r| r.enabled).cloned().collect();
        // In a session, relative output folders belong to the session (default: its Output folder).
        if let Some(s) = &self.session {
            for r in &mut recipes {
                r.output_dir = s.output_dir(&r.output_dir);
            }
        }
        if recipes.is_empty() {
            self.status = "Kein Ausgaberezept aktiviert".into();
            self.export_progress = None;
            return;
        }
        let session = self.session.as_ref().map(|s| s.name.clone()).unwrap_or_default();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.export_cancel = Some(cancel.clone());
        let shown = self.current.as_ref().and_then(|c| Some((c.meta.clone(), c.full.clone()?)));
        self.workers.export(ExportJob { items, recipes, session, cancel, shown });
    }

    /// Average camera RGB of a 7x7 spot; `image_pos` is in displayed preview pixels.
    pub(crate) fn sample_camera_rgb(&self, image_pos: Vec2) -> Option<[f32; 3]> {
        let cur = self.current.as_ref()?;
        let p = &cur.preview;
        let geo = sk_core::pipeline::geomap(&cur.meta, &cur.adjustments, self.crop_tool.is_some(), p.width, p.height);
        let mut acc = [0.0f32; 3];
        let mut n = 0.0;
        for dy in -3..=3 {
            for dx in -3..=3 {
                let (sx, sy) = geo.source_point(image_pos.x + dx as f32, image_pos.y + dy as f32);
                let (sx, sy) = (sx.round(), sy.round());
                if sx < 0.0 || sy < 0.0 || sx >= p.width as f32 || sy >= p.height as f32 {
                    continue;
                }
                let v = p.data[sy as usize * p.width + sx as usize];
                acc = [acc[0] + v[0], acc[1] + v[1], acc[2] + v[2]];
                n += 1.0;
            }
        }
        (n > 0.0).then(|| acc.map(|v| v / n))
    }

    /// The displayed color at `image_pos` (displayed preview pixels; a draft is smaller).
    pub(crate) fn shown_pixel(&self, image_pos: Vec2) -> Option<[u8; 3]> {
        let img = self.shown_image.as_ref()?;
        let size = self.view_size?;
        let (x, y) = (image_pos.x * img.size[0] as f32 / size.x, image_pos.y * img.size[1] as f32 / size.y);
        if x < 0.0 || y < 0.0 || x >= img.size[0] as f32 || y >= img.size[1] as f32 {
            return None;
        }
        let c = img.pixels[y as usize * img.size[0] + x as usize];
        Some([c.r(), c.g(), c.b()])
    }

    /// Notes the displayed color under the mouse (`None`: not over the image).
    pub(crate) fn hover_image(&mut self, ctx: &egui::Context, image_pos: Option<Vec2>) {
        let rgb = image_pos.and_then(|p| self.shown_pixel(p));
        if rgb != self.hover_rgb {
            self.hover_rgb = rgb;
            // The histogram is drawn before the viewer: once more with the new value.
            ctx.request_repaint();
        }
    }

    /// The white balance that makes the spot at `image_pos` (displayed preview pixels) neutral;
    /// `Err` with why not.
    pub(crate) fn white_balance_at(&self, image_pos: Vec2) -> Result<WhiteBalance, &'static str> {
        let avg = self.sample_camera_rgb(image_pos).ok_or("Außerhalb des Bildes")?;
        let cur = self.current.as_ref().ok_or("Kein Bild")?;
        if avg.iter().any(|v| *v <= 1e-5) || avg.iter().any(|v| *v >= 0.98) {
            return Err("Stelle ist zu dunkel oder ausgebrannt");
        }
        let (kelvin, tint) = cur.meta.color.temp_tint_for_wb([avg[1] / avg[0], 1.0, avg[1] / avg[2]]);
        Ok(WhiteBalance { mode: WbMode::Custom, kelvin, tint })
    }

    /// White balance from a neutral spot; `image_pos` is in displayed preview pixels.
    pub fn pick_white_balance(&mut self, image_pos: Vec2) {
        let wb = match self.white_balance_at(image_pos) {
            Ok(wb) => wb,
            Err(e) => {
                self.status = format!("Pipette: {e}");
                return;
            }
        };
        let Some(cur) = self.current.as_mut() else { return };
        self.status = format!("Weißabgleich: {:.0} K, Tönung {:.1}", wb.kelvin, wb.tint);
        cur.adjustments.white_balance = wb;
        // The preview of hovering is the real thing now.
        self.style_preview = None;
        self.picking_wb = false;
        self.request_render();
    }

    /// While the white balance pipette hovers the image: the image with the balance a click would
    /// give, and a magnified view of the spot with it.
    pub(crate) fn white_balance_hover(&mut self, ui: &egui::Ui, pos: egui::Pos2, img_rect: egui::Rect, scale: f32, texture: egui::TextureId) {
        let image_pos = (pos - img_rect.min) / scale;
        let result = self.white_balance_at(image_pos);
        if let (Ok(wb), Some(cur)) = (&result, self.current.as_ref()) {
            let adjustments = sk_core::params::Adjustments { white_balance: wb.clone(), ..cur.adjustments.clone() };
            self.preview_style(adjustments);
        }
        // The spot: 11 × 11 preview pixels, magnified, beside the cursor.
        const SIDE: f32 = 110.0;
        const PIXELS: f32 = 11.0;
        let painter = ui.painter();
        let mut r = egui::Rect::from_min_size(pos + egui::vec2(24.0, 24.0), egui::vec2(SIDE, SIDE));
        let clip = ui.clip_rect();
        if r.right() > clip.right() {
            r = r.translate(egui::vec2(-SIDE - 48.0, 0.0));
        }
        if r.bottom() + 24.0 > clip.bottom() {
            r = r.translate(egui::vec2(0.0, -SIDE - 72.0));
        }
        let size = img_rect.size() / scale;
        let half = egui::vec2(PIXELS, PIXELS) / 2.0;
        let uv = egui::Rect::from_min_max(((image_pos - half) / size).to_pos2(), ((image_pos + half) / size).to_pos2());
        painter.rect_filled(r.expand(3.0), 4.0, egui::Color32::from_black_alpha(220));
        painter.image(texture, r, uv, egui::Color32::WHITE);
        // The sampled middle (7 × 7 pixels around the cursor, see `sample_camera_rgb`).
        let c = r.center();
        let cell = SIDE / PIXELS;
        painter.rect_stroke(egui::Rect::from_center_size(c, egui::vec2(cell * 7.0, cell * 7.0)), 0.0, egui::Stroke::new(1.0, egui::Color32::WHITE), egui::StrokeKind::Middle);
        let text = match &result {
            Ok(wb) => format!("{:.0} K   Tönung {:+.0}", wb.kelvin, wb.tint),
            Err(e) => (*e).to_string(),
        };
        let galley = painter.layout_no_wrap(text, egui::FontId::proportional(12.0), egui::Color32::WHITE);
        let at = egui::pos2(r.center().x - galley.size().x / 2.0, r.bottom() + 8.0);
        painter.rect_filled(egui::Rect::from_min_size(at, galley.size()).expand2(egui::vec2(6.0, 3.0)), 4.0, egui::Color32::from_black_alpha(200));
        painter.galley(at, galley, egui::Color32::WHITE);
    }

    /// Skin tone target from a spot of skin; `image_pos` is in displayed preview pixels.
    pub fn pick_skin_tone(&mut self, image_pos: Vec2) {
        if self.color_pick != crate::develop_tools::ColorPick::Skin {
            return self.pick_color_zone(image_pos);
        }
        let Some(avg) = self.sample_camera_rgb(image_pos) else { return };
        let Some(cur) = self.current.as_mut() else { return };
        // Where the color adjustments see it, before the skin tone tool itself.
        let mut adj = cur.adjustments.clone();
        adj.skin_tone = Default::default();
        let [l, a, b] = Processor::new(&cur.meta, &adj).color_input(avg);
        let chroma = (a * a + b * b).sqrt();
        if chroma < 0.01 {
            self.status = "Hautton: Stelle ist zu farblos".into();
            return;
        }
        let st = &mut cur.adjustments.skin_tone;
        st.hue = (b.atan2(a).to_degrees().rem_euclid(360.0) * 10.0).round() / 10.0;
        st.chroma = (chroma * 1000.0).round() / 1000.0;
        st.lightness = (l * 1000.0).round() / 1000.0;
        self.status = format!("Hautton: Farbton {:.0}°", st.hue);
        self.picking_skin = false;
        self.request_render();
    }

    /// Picks the color of a range of one's own in the color editor (a new one, or the one being
    /// picked again); `image_pos` is in displayed preview pixels.
    pub fn pick_color_zone(&mut self, image_pos: Vec2) {
        use crate::develop_tools::ColorPick;
        let Some(avg) = self.sample_camera_rgb(image_pos) else { return };
        let target = self.color_pick;
        let Some(cur) = self.current.as_mut() else { return };
        // As the color adjustments see it (zones select by the incoming color).
        let [_, a, b] = Processor::new(&cur.meta, &cur.adjustments).color_input(avg);
        if (a * a + b * b).sqrt() < 0.01 {
            self.status = "Farbbereich: Stelle ist zu farblos".into();
            return;
        }
        let hue = (b.atan2(a).to_degrees().rem_euclid(360.0) * 10.0).round() / 10.0;
        let zones = &mut cur.adjustments.color_editor.zones;
        match target {
            ColorPick::Zone(i) if i < zones.len() => zones[i].hue = hue,
            _ if zones.len() >= sk_core::params::MAX_COLOR_ZONES => return,
            _ => {
                zones.push(sk_core::params::ColorZone { hue, ..Default::default() });
                self.color_zone = zones.len() - 1;
            }
        }
        self.status = format!("Farbbereich {}: Farbton {hue:.0}°", self.color_zone + 1);
        self.picking_skin = false;
        self.request_render();
    }

    // ---------------------------------------------------------------- events

    pub(crate) fn handle_events(&mut self, ctx: &egui::Context) {
        if let Some(panic) = crate::guard::take_panics().pop() {
            self.status = format!("{panic} (Details in panic.log)");
        }
        self.load_full_when_due(ctx);
        self.take_later_starts(ctx);
        // Only the sliders of the Belichtung tab mark their range in the histogram.
        if self.tab != Tab::Exposure {
            self.hover_zone = None;
        }
        // The grey view of the sharpening lasts only while its slider is held.
        if self.slider_view.is_some() && !ctx.input(|i| i.pointer.primary_down()) {
            self.slider_view = None;
            self.request_render();
        }
        self.pump_products();
        self.pump_hot_folder(ctx);
        self.pump_card_watch(ctx);
        self.pump_depth();
        self.poll_spot_search();
        self.pump_content(ctx);
        self.poll_cancelled();
        // The rendered preview must fit into a single GPU texture.
        let max_side = ctx.input(|i| i.max_texture_side).max(512);
        let fit_texture = |preview: Arc<LinearImage>| {
            let long = preview.width.max(preview.height);
            if long > max_side { Arc::new((*preview).clone().box_downscale(long.div_ceil(max_side))) } else { preview }
        };
        while let Ok(ev) = self.workers.events.try_recv() {
            match ev {
                // `loading` is unset if a prefetched copy was shown in the meantime.
                Event::Loaded { generation, result } if generation == self.generation && self.loading.is_some() => match result {
                    Ok((meta, preview)) => self.install(meta, fit_texture(preview), None),
                    Err(e) => {
                        self.loading = None;
                        self.current = None;
                        self.texture = None;
                        self.shown_image = None;
                        self.placeholder = None;
                        self.load_error = Some(e);
                    }
                },
                Event::Loaded { .. } => {}
                Event::Quick { generation, image } => {
                    if generation == self.generation && self.texture.is_none() {
                        self.placeholder = Some(ctx.load_texture("quick", image, TextureOptions::LINEAR));
                    }
                }
                Event::Prepared(p) if p.relocations != self.relocations => {}
                Event::Prepared(p) => {
                    let p = *p;
                    let too_big = p.preview.width.max(p.preview.height) > max_side;
                    let preview = fit_texture(p.preview);
                    let rendered = (!too_big).then(|| {
                        let image = Arc::new(p.image);
                        (ctx.load_texture("prepared", image.clone(), TextureOptions::LINEAR), p.histogram, Some(image))
                    });
                    if self.loading.as_ref() == Some(&p.meta.path) {
                        self.install(p.meta, preview, rendered.map(|rendering| (p.adjustments, rendering)));
                    } else if self.current_path().as_ref() != Some(&p.meta.path) {
                        self.remember(Ready { meta: p.meta, preview, adjustments: p.adjustments, rendered });
                    }
                }
                Event::Rendered { generation, version, draft, image, thumb, histogram, before } => {
                    if generation != self.generation {
                        continue;
                    }
                    if before && self.split_view {
                        match &mut self.before_texture {
                            Some(t) => t.set(image, TextureOptions::LINEAR),
                            None => self.before_texture = Some(ctx.load_texture("before", image, TextureOptions::LINEAR)),
                        }
                        continue;
                    }
                    if before != self.show_before {
                        continue;
                    }
                    let [image_w, image_h] = image.size;
                    // Shared with the focus analysis (no copy of the image).
                    let image = Arc::new(image);
                    // Also with the clip warning or a mask overlay: they hardly change the sharpness,
                    // and the framing (crop, rotation) must be current.
                    if !draft
                        && !before
                        && let Some(path) = self.current_path()
                    {
                        self.request_focus(&path, &image, Some(version));
                    }
                    self.shown_image = Some(image.clone());
                    match &mut self.texture {
                        Some(t) => t.set(image, TextureOptions::LINEAR),
                        None => self.texture = Some(ctx.load_texture("viewer", image, TextureOptions::LINEAR)),
                    }
                    self.texture_version = version;
                    self.texture_draft = draft;
                    let size = Vec2::new(image_w as f32, image_h as f32);
                    let draft_fits = self.view_size.is_some_and(|v| (v.x / v.y - size.x / size.y).abs() < 0.01);
                    if !draft {
                        self.view_size = Some(size);
                    } else if !draft_fits {
                        // Unknown size of the full rendering: estimate it from the preview.
                        let k = self.current.as_ref().map_or(2.0, |c| c.preview.width as f32 / size.x).round().max(1.0);
                        self.view_size = Some(size * k);
                    }
                    self.placeholder = None;
                    self.histogram = Some(histogram);
                    self.prefetch_neighbours();
                    if let (Some(thumb), Some(path)) = (thumb, self.current_path()) {
                        self.set_thumb(ctx, path, thumb);
                    }
                }
                Event::RenderedPart { generation, version, x, y, image } => {
                    if generation != self.generation {
                        continue;
                    }
                    let fits = |t: &TextureHandle| x + image.size[0] <= t.size()[0] && y + image.size[1] <= t.size()[1];
                    match &mut self.texture {
                        Some(t) if !self.texture_draft && fits(t) => {
                            t.set_partial([x, y], image, TextureOptions::LINEAR);
                            self.texture_version = version;
                        }
                        // The shown image changed in the meantime: render it whole.
                        _ => {
                            self.whole_sent = None;
                            self.request_render();
                        }
                    }
                }
                Event::Thumbnail { path, image } => self.set_thumb(ctx, path, image),
                Event::ProxyProgress(p) => self.proxy_progress = p,
                Event::Proof { generation, version, key, result } => {
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(p) => {
                            let texture = ctx.load_texture("proof", p.image, TextureOptions::LINEAR);
                            // Only a proof of the state still shown can be found again.
                            let state = if version == self.edit_version { self.proof_state() } else { None };
                            let proof = ProofView { version, key, state, texture, width: p.width, height: p.height, file_size: p.file_size };
                            if proof.state.is_some() {
                                self.proof_cache.retain(|c| c.state != proof.state || c.key != key);
                                self.proof_cache.push(proof.clone());
                                if self.proof_cache.len() > PROOF_CACHE_MAX {
                                    self.proof_cache.remove(0);
                                }
                            }
                            self.proof = Some(proof);
                        }
                        Err(e) => self.report_error(format!("Ausgabevorschau fehlgeschlagen: {e}")),
                    }
                }
                Event::FullLoaded { generation, result } => {
                    if generation == self.generation
                        && let Some(cur) = &mut self.current
                    {
                        match result {
                            Ok(image) => cur.full = Some(image),
                            Err(e) => self.report_error(format!("Volle Auflösung nicht geladen, die Ansicht bleibt bei der Vorschau: {e}")),
                        }
                    }
                }
                Event::TileRendered { generation, version, index, region, level, full_size, image, focus } => {
                    if generation != self.generation {
                        continue;
                    }
                    if level == 1 || self.tiles.full_size == (0, 0) {
                        self.tiles.full_size = full_size;
                    }
                    match index {
                        Some(index) => {
                            if version != self.edit_version {
                                continue;
                            }
                            if self.tiles.version != version {
                                self.tiles.version = version;
                                self.tiles.textures.clear();
                                self.tiles.focus.clear();
                            }
                            match focus {
                                Some(f) => {
                                    self.tiles.focus.insert(index, crate::focus::FocusMap::new(image.size, f));
                                }
                                None => {
                                    self.tiles.focus.remove(&index);
                                }
                            }
                            let texture = ctx.load_texture(format!("tile{index:?}"), image, TextureOptions::LINEAR);
                            self.tiles.textures.insert(index, texture);
                        }
                        // The newest view rendering is shown even if the next edit is already on its
                        // way: while dragging, versions change faster than they can be rendered.
                        None => match &mut self.tiles.view {
                            Some(v) if v.version > version => {}
                            Some(v) if !self.tiles.view_kept => {
                                v.focus = focus.map(|f| crate::focus::FocusMap::new(image.size, f));
                                v.texture.set(image, TextureOptions::LINEAR);
                                (v.region, v.level, v.version) = (region, level, version);
                            }
                            _ => {
                                let focus = focus.map(|f| crate::focus::FocusMap::new(image.size, f));
                                let texture = ctx.load_texture("view tile", image, TextureOptions::LINEAR);
                                self.tiles.view = Some(ViewTile { region, level, version, texture, focus });
                                self.tiles.view_kept = false;
                            }
                        },
                    }
                }
                Event::ExportProgress { done, total, last } => {
                    self.export_progress = (done < total).then_some((done, total));
                    match last {
                        Ok(p) => self.export_log.push(format!("✔ {}", p.display())),
                        Err(e) => {
                            self.export_log.push(format!("✖ {e}"));
                            self.export_errors += 1;
                        }
                    }
                    if done == total {
                        if self.export_errors > 0 {
                            self.report_error(format!("Export abgeschlossen, {} von {total} fehlgeschlagen (Details im Tab „Ausgabe“)", self.export_errors));
                        } else {
                            self.status = format!("Export abgeschlossen ({total})");
                        }
                        self.export_cancel = None;
                    }
                }
                Event::ExportCancelled { done, total } => {
                    self.export_progress = None;
                    self.export_cancel = None;
                    self.status = format!("Export abgebrochen ({done} von {total} fertig)");
                }
                Event::AiMask { generation, layer, kind, result } => {
                    self.ai_busy = false;
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(m) => {
                            // An object replaces its previous result (what the mask held before stays).
                            // The layer may have moved (others deleted) or be gone (undone).
                            let Some(index) = self.layer_index(layer) else { continue };
                            let base = self.object_session.as_ref().filter(|s| s.layer == layer).map(|s| s.base.clone());
                            self.edit(|a| {
                                if let Some(l) = a.layers.get_mut(index) {
                                    let old = match base {
                                        Some(b) => b,
                                        None => l.mask.ai.take(),
                                    };
                                    l.mask.ai = Some(merge_ai(old, m, kind));
                                }
                            });
                            self.status = "Maske erstellt".into();
                        }
                        Err(e) if e == "OBJECT_MODEL_MISSING" => {
                            self.status = "Objekt auswählen: das KI-Modell wird noch geladen …".into();
                        }
                        Err(e) if e == "MODEL_MISSING" => {
                            self.status = "Motiv auswählen: das KI-Modell wird noch geladen …".into();
                        }
                        Err(e) => self.report_error(format!("Maske fehlgeschlagen: {e}")),
                    }
                }
                Event::LensDb(db) => {
                    self.lens_db = Some(db);
                    self.lens_match = None;
                    if self.auto_lens_profile() {
                        self.request_render();
                    }
                }
                Event::LensDbDownloading(on) => self.lens_db_downloading = on,
                Event::StyleThumb { key, id, image, snapshots: false } => self.style_thumb_arrived(ctx, key, id, image),
                Event::StyleThumb { key, id, image, snapshots: true } => self.snapshot_thumb_arrived(ctx, key, id, image),
                Event::CompareImage { path, image } => {
                    // The current image is shown from its live rendering.
                    if self.compare_requested.remove(&path) && self.current_path().as_ref() != Some(&path) {
                        let image = Arc::new(image);
                        self.request_focus(&path, &image, None);
                        match self.compare_textures.get_mut(&path) {
                            Some(t) => t.set(image, TextureOptions::LINEAR),
                            None => {
                                let t = ctx.load_texture(format!("compare:{}", path.display()), image, TextureOptions::LINEAR);
                                self.compare_textures.insert(path, t);
                            }
                        }
                    }
                }
                Event::CompareDetail { version, uv, width, full_res, image, before: true, .. } => self.before_detail_received(ctx, version, uv, width, full_res, image),
                Event::CompareDetail { path, version, uv, width, full_res, image, focus, before: false } => {
                    self.detail_received(ctx, path, version, uv, width, full_res, image, focus);
                }
                Event::LookMatched { run, path, opts, result } => self.look_matched(run, path, opts, result),
                Event::LookRef { r, result } => self.look_ref_arrived(ctx, r, result),
                Event::LookSimilarity { path, refs, values } => self.look_similarity = Some(crate::look::LookSimilarity { path, refs, values }),
                Event::AutoAdjusted { run, path, kind, result } => self.auto_adjusted(run, path, kind, result),
                Event::Focus { path, version, size, sharpness } => self.focus_received(path, version, size, sharpness),
                Event::ThumbFocus { path, size, sharpness } => {
                    // Not requested (any more): the thumbnail changed meanwhile.
                    if self.thumb_focus_requested.contains(&path) {
                        self.thumb_focus.insert(path, crate::focus::FocusMap::new(size, sharpness));
                    }
                }
                Event::FolderLoaded { run, files } => self.folder_loaded(run, files),
                Event::IndexProgress { done, total } => {
                    self.index_progress = (done < total).then_some((done, total));
                }
                Event::IndexDone { catalog, indexed, failed, import } => {
                    self.index_progress = None;
                    if catalog != self.catalog_path() {
                        continue;
                    }
                    if import {
                        let msg = format!("Import: {}{}", crate::widgets::image_count(indexed), if failed > 0 { format!(", {failed} Fehler") } else { String::new() });
                        if failed > 0 {
                            self.report_error(msg);
                        } else {
                            self.status = msg;
                        }
                        self.open_scope(Scope::LastImport);
                    } else if indexed > 0 || failed > 0 {
                        self.reload_entries();
                    }
                    self.select_created();
                }
                Event::JobProgress { id, progress } => self.job_progress(id, progress),
                Event::Removal { generation, replaces, result } => self.removal_done(generation, replaces, result),
                Event::RemovalProgress { generation, progress } => {
                    if generation == self.generation {
                        self.removal_progress = progress;
                    }
                }
                Event::JobDone { id, label, result } => self.job_done(id, label, result),
            }
        }
    }

    pub(crate) fn set_thumb(&mut self, ctx: &egui::Context, path: PathBuf, image: egui::ColorImage) {
        // A new thumbnail shows a changed image: its focus mask is made again.
        self.thumb_focus.remove(&path);
        self.thumb_focus_requested.remove(&path);
        match self.thumbs.get_mut(&path) {
            Some(t) => t.set(image, TextureOptions::LINEAR),
            // Previews made in the background announce every image: only those the browser has
            // shown are kept (the others come from the disk cache when they appear).
            None if !self.thumb_requested.contains(&path) => {}
            None => {
                let tex = ctx.load_texture(format!("thumb:{}", path.display()), image, TextureOptions::LINEAR);
                self.thumbs.insert(path, tex);
                self.trim_thumbs();
            }
        }
    }

    /// Drops the thumbnails not drawn for the longest time once there are more than
    /// [`MAX_THUMBS`] (up to 256 KB each): scrolling through a large catalog must not fill the memory.
    fn trim_thumbs(&mut self) {
        if self.thumbs.len() <= MAX_THUMBS {
            return;
        }
        let mut by_age: Vec<(u64, PathBuf)> = self.thumbs.keys().map(|p| (self.thumb_seen.get(p).copied().unwrap_or(0), p.clone())).collect();
        by_age.sort_unstable_by_key(|(seen, _)| *seen);
        for (_, p) in by_age.into_iter().take(MAX_THUMBS / 4) {
            self.thumbs.remove(&p);
            self.thumb_seen.remove(&p);
            self.thumb_requested.remove(&p);
            self.thumb_focus.remove(&p);
            self.thumb_focus_requested.remove(&p);
        }
    }

    /// Thumbnails of images no longer listed (another folder or album) are dropped.
    pub(crate) fn forget_unlisted_thumbs(&mut self) {
        let listed: HashSet<&PathBuf> = self.entries.iter().map(|e| &e.path).collect();
        self.thumbs.retain(|p, _| listed.contains(p));
        self.thumb_seen.retain(|p, _| listed.contains(p));
        self.thumb_requested.retain(|p| listed.contains(p));
        self.thumb_focus.retain(|p, _| listed.contains(p));
        self.thumb_focus_requested.retain(|p| listed.contains(p));
        // Else the workers still make those of the folder before (thousands after scrolling).
        self.workers.forget_thumbnails(|p| listed.contains(&p.to_path_buf()));
    }

    pub(crate) fn send_render(&mut self) {
        // The mask overlay comes and goes (M, or while painting a mask): preview and tiles
        // must be rendered again with or without it.
        let overlay = self.mask_overlay();
        if overlay != self.rendered_mask_overlay {
            self.rendered_mask_overlay = overlay;
            self.request_render();
        }
        // A draft was shown while dragging: render at full resolution once released (also
        // without reduction, so that the final state is cached).
        if (self.texture_draft || self.drag_rendered) && !self.pointer_down && !self.render_requested {
            self.texture_draft = false;
            self.drag_rendered = false;
            self.render_requested = true;
        }
        if !self.render_requested {
            return;
        }
        self.render_requested = false;
        if self.split_view
            && let Some(cur) = &self.current
        {
            let key = sk_core::cache::fnv1a(
                format!("{}|{}|{}", self.generation, cur.adjustments.rotation, serde_json::to_string(&cur.adjustments.geometry).unwrap_or_default()).as_bytes(),
            );
            if self.before_key != Some(key) {
                self.before_key = Some(key);
                self.workers.render_before(RenderJob {
                    generation: self.generation,
                    version: self.edit_version,
                    meta: cur.meta.clone(),
                    preview: cur.preview.clone(),
                    adjustments: cur.adjustments.clone(),
                    clip_warning: false,
            slider_view: None,
                    before: true,
                    ignore_crop: false,
                    mask_overlay: None,
                    cache_as: None,
                    draft: 1,
                    softproof: None,
                    part: None,
                });
            }
        }
        let softproof = self.active_softproof();
        // Painting: only what the brush changed, at full resolution, on top of the shown image
        // (the whole image once if it is not complete, so that the next parts can follow).
        let (painting, part) = self.painted_part(softproof.is_some());
        let draft = match (self.pointer_down, self.view_magnified) {
            // The button is held, but nothing is dragged.
            _ if painting || self.tool_peek.is_some() => 1,
            (false, _) => 1,
            (true, false) => self.drag_draft_level(),
            // Zoomed in, the view draft covers the screen; this only feeds the histogram.
            (true, true) => 4,
        };
        self.drag_rendered |= self.pointer_down && self.current.is_some();
        let peek = self.tool_peek;
        self.whole_sent = (draft == 1 && !self.show_before && self.style_preview.is_none() && peek.is_none() && self.slider_view.is_none() && self.current.is_some())
            .then_some(self.edit_version);
        if let Some(cur) = &self.current {
            // A style preview or a tool left out is shown, but never cached.
            let adjustments = self.style_preview.clone().unwrap_or_else(|| self.shown_adjustments());
            self.workers.render(RenderJob {
                generation: self.generation,
                version: self.edit_version,
                adjustments,
                draft,
                cache_as: (!self.pointer_down && self.style_preview.is_none() && peek.is_none() && self.slider_view.is_none()).then(|| (cur.meta.path.clone(), self.session_root())),
                meta: cur.meta.clone(),
                preview: cur.preview.clone(),
                clip_warning: self.clip_warning,
                slider_view: self.slider_view,
                before: self.show_before,
                ignore_crop: self.crop_tool.is_some(),
                mask_overlay: self.mask_overlay(),
                softproof,
                part,
            });
        }
    }

    /// Notes that the brush painted along `trail` (screen positions: the point before the last
    /// one, the last one and the new ones) with radius `r` on the image shown in `img_rect`, in
    /// the last edit.
    pub(crate) fn note_painted(&mut self, img_rect: egui::Rect, trail: &[egui::Pos2], r: f32) {
        // The smoothed path between the last points still changes with the next one; a little
        // more for its bends and the edge pixels.
        let rect = trail.iter().fold(egui::Rect::NOTHING, |a, p| a.union(egui::Rect::from_two_pos(*p, *p)));
        let rect = rect.expand(r * 1.25 + 2.0);
        let size = img_rect.size().max(egui::vec2(1.0, 1.0));
        let rect = egui::Rect::from_min_max(((rect.min - img_rect.min) / size).to_pos2(), ((rect.max - img_rect.min) / size).to_pos2());
        let version = self.edit_version;
        self.painted = match self.painted {
            // The edit before was painting as well: one area.
            Some(p) if p.version + 1 == version => Some(Painted { version, rect: p.rect.union(rect), ..p }),
            _ => Some(Painted { base: version.saturating_sub(1), version, rect }),
        };
    }

    /// Whether the brush painted in a view shown by parts, and the part to render for it
    /// (output pixels of the preview's rendering) if nothing else changed since the shown
    /// image was complete.
    fn painted_part(&mut self, softproof: bool) -> (bool, Option<sk_core::geometry::Region>) {
        let Some(p) = self.painted.take() else { return (false, None) };
        let plain_view = self.pointer_down
            && !self.view_magnified
            && !self.show_before
            && !self.split_view
            && !softproof
            && self.style_preview.is_none()
            && self.crop_tool.is_none()
            && self.straighten_tool.is_none();
        if !plain_view {
            return (false, None);
        }
        let Some(size) = self.view_size.filter(|_| p.version == self.edit_version && self.whole_sent == Some(p.base)) else { return (true, None) };
        let x0 = (p.rect.min.x * size.x).floor().clamp(0.0, size.x) as usize;
        let y0 = (p.rect.min.y * size.y).floor().clamp(0.0, size.y) as usize;
        let x1 = (p.rect.max.x * size.x).ceil().clamp(0.0, size.x) as usize;
        let y1 = (p.rect.max.y * size.y).ceil().clamp(0.0, size.y) as usize;
        (true, (x1 > x0 && y1 > y0).then(|| sk_core::geometry::Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }))
    }

    /// The tab with the settings of the tool working in the viewer, if one is.
    pub(crate) fn viewer_tool_tab(&self) -> Option<Tab> {
        if let Some(t) = self.local_tool {
            Some(t.tab())
        } else if self.crop_tool.is_some() || self.straighten_tool.is_some() {
            Some(Tab::Lens)
        } else if self.picking_wb || self.picking_skin {
            Some(Tab::Color)
        } else if self.picking_focus {
            Some(Tab::Effects)
        } else {
            match self.target_tool {
                Some(crate::target_tool::TargetTool::Curve) => Some(Tab::Exposure),
                Some(crate::target_tool::TargetTool::Colors(_)) => Some(Tab::Color),
                None => None,
            }
        }
    }

    /// A tool working in the viewer (crop, straighten, pickers, brushes …): Esc ends it first.
    pub(crate) fn viewer_tool_active(&self) -> bool {
        self.picking_wb
            || self.picking_skin
            || self.picking_focus
            || self.target_tool.is_some()
            || self.local_tool.is_some()
            || self.straighten_tool.is_some()
            || self.crop_tool.is_some()
    }

    pub(crate) fn shortcuts(&mut self, ctx: &egui::Context) {
        // A shortcut being recorded in the shortcut editor does nothing else.
        if self.shortcut_editor.recording.is_some() {
            return;
        }
        // A dialog (or the about card) keeps Ctrl+K too: the palette's commands would act behind it.
        let dialog_open = self.splash.as_ref().is_some_and(|s| s.is_about()) || ctx.memory(|m| m.top_modal_layer()).is_some();
        if (self.palette.open || !dialog_open) && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
            self.palette.toggle();
        }
        // While a menu, a dialog or the palette is open the keyboard belongs to it, as in native
        // applications (Ctrl+Entf must not trash the selection behind the rename dialog).
        // A focused slider or button keeps only the keys it uses itself (arrows, space); only a
        // text field takes them all. The about card is no modal, but closes with Esc itself.
        if dialog_open || self.palette.open || self.settings.open || self.copy_dialog.tools.is_some() || ctx.text_edit_focused() || egui::Popup::is_any_open(ctx) {
            return;
        }
        // Ctrl+1 … Ctrl+0: the tool tabs in rail order.
        for tab in Tab::ALL {
            if let Some(key) = tab.key()
                && ctx.input_mut(|inp| inp.consume_key(Modifiers::COMMAND, key))
            {
                self.open_tab(tab);
            }
        }
        // Everything else comes from the command list (see `commands`).
        self.command_shortcuts(ctx);
        let pressed = |k: Key, m: Modifiers| ctx.input_mut(|i| i.consume_key(m, k));
        // The print bar: Enter prints.
        if self.print.bar && pressed(Key::Enter, Modifiers::NONE) {
            self.print_selection();
        }
        if pressed(Key::Escape, Modifiers::NONE) {
            // Esc first ends a tool, then a view, then full screen.
            if self.print.bar {
                self.leave_print_bar();
            } else if self.viewer_tool_active() {
                self.cancel_viewer_tools();
            } else if !self.leave_view() && self.fullscreen {
                self.toggle_fullscreen(ctx);
            }
        }
    }

    /// Esc: back from before/after, the split views, the output preview and 100 % to the plain
    /// view. Softproof and print preview stay on, they're set up to be kept. False if none was on.
    pub(crate) fn leave_view(&mut self) -> bool {
        let on = self.show_before || self.split_view || self.proof_view || (self.zoom.is_some() && !self.print.zoom);
        if self.show_before {
            self.toggle_before();
        }
        self.set_split(None);
        self.proof_view = false;
        if !self.print.zoom {
            self.zoom_fit();
        }
        on
    }

    // ---------------------------------------------------------------- layout

    /// Closing while work is running (export, merge, removing, indexing …) asks first; quitting
    /// then cancels it.
    fn confirm_quit(&mut self, ctx: &egui::Context) {
        let mut busy: Vec<String> = self.activities().into_iter().map(|a| a.label).collect();
        if !self.unsaved.is_empty() {
            busy.push(format!("Einstellungen von {} konnten nicht gespeichert werden und gehen verloren", crate::widgets::images_dative(self.unsaved.len())));
        }
        if ctx.input(|i| i.viewport().close_requested()) && !busy.is_empty() && !self.quit_confirmed {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.quit_asked = true;
        }
        if !self.quit_asked {
            return;
        }
        if busy.is_empty() {
            self.quit_asked = false;
            return;
        }
        let dialog = crate::dialog::Dialog::new("quit", crate::theme::icon::SIGN_OUT, "Silberkorn beenden?")
            .subtitle("Bereits fertige Dateien bleiben erhalten")
            .tone(crate::dialog::Tone::Warn)
            .width(420.0);
        let modal = dialog.show(ctx, |ui| {
            crate::dialog::card(ui, "Noch nicht fertig", None, |ui| {
                for b in &busy {
                    ui.label(format!("•  {b}"));
                }
            });
            crate::dialog::note(ui, "Beim Beenden wird es abgebrochen.");
            let mut choice = None;
            crate::dialog::footer(ui, |ui| {
                if crate::dialog::default_button(ui, true, crate::dialog::primary("Weiterarbeiten")) {
                    choice = Some(false);
                }
                if ui.add(crate::dialog::danger("Trotzdem beenden")).clicked() {
                    choice = Some(true);
                }
            });
            choice
        });
        match modal.inner {
            Some(true) => {
                for a in self.activities() {
                    if let Some(c) = a.cancel {
                        c.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                self.quit_confirmed = true;
                self.quit_asked = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Some(false) => self.keep_working(),
            None if modal.should_close() => self.keep_working(),
            None => {}
        }
    }

    /// "Weiterarbeiten": the program stays open, also after "Jetzt neu starten" of an update
    /// (the installer then waits for quitting, without starting the program again).
    pub(crate) fn keep_working(&mut self) {
        self.quit_asked = false;
        self.restart_cancelled();
    }

    /// End of every frame (also in full screen): pending actions, saving and rendering.
    pub(crate) fn finish_frame(&mut self, ctx: &egui::Context) {
        self.splash_ui(ctx);
        hover_cursor(ctx);
        self.run_pending();
        // The pointer left the styles: back to the real adjustments.
        if !self.style_hovered && self.style_preview.take().is_some() {
            self.request_render();
        }

        // Commit edits once the user lets go of the mouse (one undo step per gesture). Arrow keys
        // and wheel notches change a value step by step: the steps of one control are one gesture
        // until they pause. Any other change (another control, a button, an action) ends them
        // first, as an undo step of their own. A crop is one step from opening the tool to
        // closing it, however often the frame is adjusted.
        if !ctx.input(|i| i.pointer.any_down()) && !self.viewer_pointer_down && self.crop_tool.is_none() {
            let pending = crate::widgets::take_steps(ctx);
            let mut other = std::mem::take(&mut self.steps_ended);
            if let Some((base, source)) = self.step_base.take() {
                let changed = self.current.as_ref().is_some_and(|c| c.adjustments != base);
                if changed && !pending.is_some_and(|p| p.now && p.source == source) {
                    self.end_steps_at(base);
                    // Steps of another control start new steps; anything else is committed.
                    other |= !pending.is_some_and(|p| p.now);
                }
            }
            match pending {
                Some(p) if !other => {
                    self.step_base = self.current.as_ref().map(|c| (c.adjustments.clone(), p.source));
                    ctx.request_repaint_after(Duration::from_secs_f64(p.left));
                }
                _ => {
                    if other {
                        crate::widgets::end_steps(ctx);
                    }
                    self.commit_and_save();
                }
            }
        }
        self.sync_softproof();
        self.send_render();
        self.update_proof(ctx);
        self.fade_in(ctx);
        if self.brushes_changed_at.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            self.brushes_changed_at = None;
            self.save_settings();
        }
        if self.viewer_window_moved.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            self.viewer_window_moved = None;
            self.save_settings();
        }
        self.debug_screenshot(ctx);
    }

    fn debug_screenshot(&mut self, ctx: &egui::Context) {
        let Some((_, shown_at)) = &mut self.screenshot else { return };
        let now = ctx.input(|i| i.time);
        let empty = self.entries.is_empty() && self.loading.is_none() && !self.folder_loading;
        if (self.texture.is_some() || self.grid_view || empty) && shown_at.is_none() {
            *shown_at = Some(now);
            // Optional tool states for screenshots.
            if std::env::var_os("SILBERKORN_PRINT_TEST").is_some() {
                self.print_selection();
            }
            if std::env::var_os("SILBERKORN_CROP").is_some() {
                self.start_crop_tool();
            }
            if std::env::var_os("SILBERKORN_SELECT_ALL").is_some() {
                self.select_all();
            }
            if let Some(i) = std::env::var("SILBERKORN_LAYER").ok().and_then(|v| v.parse().ok()) {
                self.active_layer = Some(i);
                self.show_mask = std::env::var_os("SILBERKORN_MASK").is_some();
                self.request_render();
            }
            if std::env::var_os("SILBERKORN_FOCUS").is_some() {
                self.toggle_focus_mask();
            }
            if std::env::var_os("SILBERKORN_VIEW100").is_some() {
                self.toggle_zoom_100();
            }
            if std::env::var_os("SILBERKORN_COMPARE").is_some() {
                self.select_all();
                self.toggle_reference();
                if std::env::var_os("SILBERKORN_ZOOM").is_some() {
                    (self.compare_zoom, self.compare_center) = (8.0, egui::vec2(0.45, 0.35));
                }
            }
            if std::env::var_os("SILBERKORN_SPLIT").is_some() {
                self.toggle_split();
            }
            if std::env::var_os("SILBERKORN_SIDE").is_some() {
                self.toggle_side_by_side();
            }
            if let Some(source) = std::env::var_os("SILBERKORN_IMPORT") {
                self.open_import(PathBuf::from(source), true);
            }
            if let Ok(template) = std::env::var("SILBERKORN_RENAME") {
                self.select_all();
                self.open_rename();
                if let Some(d) = &mut self.rename {
                    d.template = template;
                }
            }
            if std::env::var_os("SILBERKORN_UPRIGHT").is_some() {
                self.auto_tool(sk_core::tools::Tool::Perspective);
            }
            if std::env::var_os("SILBERKORN_KEYSTONE").is_some() {
                self.start_keystone_guides(crate::crop::GuideMode::Both);
            }
            if std::env::var_os("SILBERKORN_GUIDES").is_some() {
                self.guides = crate::guides::Guides::Thirds;
            }
            if let Some(text) = std::env::var("SILBERKORN_WATERMARK").ok()
                && let Some(r) = self.recipes.get_mut(self.selected_recipe)
            {
                r.watermark = sk_core::watermark::Watermark { enabled: true, text, size: 6.0, opacity: 0.8, ..Default::default() };
            }
            self.proof_view |= std::env::var_os("SILBERKORN_PROOF").is_some();
            // The print page of the Ausgabe tab.
            self.output_print |= std::env::var_os("SILBERKORN_DRUCK").is_some();
            // `contain` or `fill`: print preview on 13 × 18 cm.
            if let Ok(fit) = std::env::var("SILBERKORN_PRINT") {
                if !self.print.on {
                    self.toggle_print_preview();
                }
                self.print.settings.format = sk_core::print::PRESETS[2].1;
                self.print.settings.fit = if fit.starts_with("fill") { sk_core::print::Fit::Fill } else { sk_core::print::Fit::Contain };
                // `…,seite`: with margin, border, crop marks and caption.
                if fit.contains(",seite") {
                    let s = &mut self.print.settings;
                    (s.margin_mm, s.border_mm, s.crop_marks, s.caption) = (12.0, 0.5, true, sk_core::print::Caption::Both);
                }
                // `…,foto`: a 9 × 13 on A4.
                if fit.contains(",foto") {
                    self.print.settings.format = sk_core::print::PRESETS[5].1;
                    self.print.settings.image_size = Some(crate::print_preview::PHOTO_SIZES[0].1);
                }
                // `…,leiste`: the print bar (Strg+P).
                if fit.contains(",leiste") {
                    self.enter_print_bar();
                }
            }
            // Brush rendering check: a curved remove stroke and a soft mask stroke.
            if std::env::var_os("SILBERKORN_BRUSHDEMO").is_some() {
                let curve = |y: f32, amp: f32| (0..60).map(|i| {
                    let t = i as f32 / 59.0;
                    [0.15 + 0.7 * t, y + amp * (t * 9.0).sin()]
                }).collect::<Vec<_>>();
                let stroke = |pts, r, hard, flow, op| sk_core::params::BrushStroke { points: pts, radius: r, hardness: hard, flow, erase: false, opacity: op, auto_mask: false, build_up: true, tolerance: 50.0 };
                self.set_local_tool(crate::layers::LocalTool::Remove);
                self.remove_strokes = vec![stroke(curve(0.3, 0.08), 0.012, 0.8, 1.0, 1.0)];
                // Automatic masking: a big brush along the sky above the trees.
                if std::env::var_os("SILBERKORN_AUTOMASK").is_some() {
                    self.remove_strokes = vec![sk_core::params::BrushStroke { auto_mask: true, ..stroke(curve(0.12, 0.02), 0.06, 0.5, 1.0, 1.0) }];
                }
                self.edit(|a| a.layers.push(sk_core::params::Layer {
                    name: "Demo".into(),
                    mask: sk_core::params::Mask { strokes: vec![stroke(curve(0.7, 0.06), 0.03, 0.0, 0.3, 0.8)], ..Default::default() },
                    adjustments: sk_core::params::LayerAdjustments { exposure: 1.0, ..Default::default() },
                    ..Default::default()
                }));
                self.active_layer = Some(0);
                self.show_mask = true;
                self.request_render();
            }
            // Shows the activity display (as during a removal).
            if std::env::var_os("SILBERKORN_BUSY").is_some() {
                (self.inpaint_busy, self.removal_progress) = (true, 0.4);
            }
            if std::env::var_os("SILBERKORN_MERGE").is_some() {
                self.select_all();
                self.open_merge(crate::merge::MergeKind::Panorama);
            }
            if std::env::var_os("SILBERKORN_SOFTPROOF").is_some() {
                self.tab = Tab::Output;
                self.edit(|a| a.saturation = 60.0);
                self.toggle_softproof();
            }
            // Layout only (the window itself stays as it is).
            self.fullscreen |= std::env::var_os("SILBERKORN_FULLSCREEN").is_some();
        }
        // Wait for the sharp view region when zoomed in.
        if std::env::var_os("SILBERKORN_VIEW100").is_some() && !self.tiles.view.as_ref().is_some_and(|v| v.version == self.edit_version && v.level == 1) {
            if let Some((_, Some(t))) = &mut self.screenshot {
                *t = now;
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        // Wait for the proof (it needs the full resolution).
        if self.proof_view && !self.proof.as_ref().is_some_and(|p| p.version == self.edit_version) {
            if let Some((_, Some(t))) = &mut self.screenshot {
                *t = now;
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        // Wait for the import dialog's check.
        if self.import.as_ref().is_some_and(|d| d.checking()) {
            if let Some((_, Some(t))) = &mut self.screenshot {
                *t = now;
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        let wants_zoom = std::env::var_os("SILBERKORN_ZOOM").is_some();
        if wants_zoom && self.zoom.is_none() && self.current.as_ref().is_some_and(|c| c.full.is_some()) {
            self.toggle_zoom_100();
            if let Some((_, Some(t))) = &mut self.screenshot {
                *t = now;
            }
        }
        if wants_zoom && self.zoom.is_none() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        let Some((path, shown_at)) = &mut self.screenshot else { return };
        if let Some(t) = *shown_at {
            // A print started for the test (`SILBERKORN_PRINT_TEST`) finishes first.
            if now - t > 2.5 && now - t < 100.0 && self.print.job.is_none() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                *shown_at = Some(t - 1000.0);
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        let shot = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = shot {
            if let Some(buf) = ::image::RgbaImage::from_raw(img.size[0] as u32, img.size[1] as u32, img.as_raw().to_vec()) {
                let _ = buf.save(&*path);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Union (max) of an existing AI mask with a new one of the same kind of resolution. The kind
/// stays what made it ("sky" …) while only one kind went into it, else "ai".
fn merge_ai(old: Option<sk_core::params::AiMask>, new: sk_ai::MaskImage, kind: &str) -> sk_core::params::AiMask {
    let kind = match &old {
        Some(o) if o.kind != kind => "ai".to_string(),
        _ => kind.to_string(),
    };
    let mut data = new.data;
    if let Some(o) = old
        && o.width > 0
        && o.height > 0
    {
        for (i, v) in data.iter_mut().enumerate() {
            let (x, y) = (i % new.width, i / new.width);
            let ox = (x * o.width / new.width).min(o.width - 1);
            let oy = (y * o.height / new.height).min(o.height - 1);
            *v = (*v).max(o.data[oy * o.width + ox]);
        }
    }
    sk_core::params::AiMask { kind, width: new.width, height: new.height, data: data.into(), depth: None }
}

impl App {
    /// A frame ended in a panic (a bug in the UI code): the rest of it is skipped and the next
    /// one is drawn as usual, the status bar shows the error (see `guard`). Edits are saved
    /// right away; if every frame fails, the app saves and closes instead of hanging.
    fn frame_panicked(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.frame_panics.retain(|t| now.duration_since(*t) < std::time::Duration::from_secs(10));
        self.frame_panics.push(now);
        let _ = crate::guard::catch(|| self.commit_and_save());
        if self.frame_panics.len() >= 20 {
            log::error!("Jeder Frame scheitert, Silberkorn wird beendet");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }

    fn draw_frame(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Drawing this frame will fail and the app starts anew: save what `on_exit` would.
        if crate::guard::display_lost() && !self.saved_for_restart {
            self.saved_for_restart = true;
            self.end_viewer_tools();
            self.commit_and_save();
            self.save_settings();
        }
        self.native_window = crate::window_placement::native_handle(frame);
        crate::window_placement::drop_captions();
        self.finish_leaving_fullscreen(&ctx);
        self.restore_window_animations();
        self.pixels_per_point = ctx.pixels_per_point();
        self.log_geometry(&ctx);
        self.check_click(&ctx);
        if self.viewer_detached() && !self.viewer_window_shown {
            self.monitors = crate::viewer_window::monitors(frame, self.pixels_per_point);
        }
        // Background previews wait while the user is doing something.
        let input = ctx.input(|i| i.pointer.any_down() || i.events.iter().any(|e| !matches!(e, egui::Event::PointerMoved(_) | egui::Event::MouseMoved(_))));
        if input || self.loading.is_some() || self.render_requested {
            self.workers.touch();
        }
        self.pointer_down = ctx.input(|i| i.pointer.any_down()) || self.viewer_pointer_down;
        if !self.pointer_down {
            (self.drag_draft_level, self.drag_view_level) = (None, None);
        }
        // The space bar pans the image: it must not also press the focused button again.
        if ctx.input(|i| i.key_pressed(egui::Key::Space))
            && !ctx.text_edit_focused()
            && let Some(id) = ctx.memory(|m| m.focused())
        {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        if !crate::browser::SPEED_KEYS.iter().any(|(k, _)| ctx.input(|i| i.key_down(*k))) {
            self.speed_message = None;
        }
        self.handle_events(&ctx);
        // While a layer is chosen, tabs that only change the whole image can't be open.
        if !self.tab_available(self.tab) {
            self.tab = Tab::Layers;
        }
        // Another tab: a tool working in the viewer ends when its panel is gone, the same for
        // all of them (keystone lines and the crop are kept, as when another tool starts).
        if self.tab != self.tab_shown {
            self.tab_shown = self.tab;
            if let Some(t) = self.local_tool.filter(|t| t.tab() != self.tab) {
                self.set_local_tool(t);
            } else if self.viewer_tool_tab().is_some_and(|t| t != self.tab) {
                self.end_viewer_tools();
            }
        }
        self.confirm_quit(&ctx);
        self.prune_view_caches();
        self.style_hovered = false;
        self.shortcuts(&ctx);
        crate::widgets::begin_wheel_gesture(&ctx);
        let title = self.session.as_ref().map_or_else(|| "Silberkorn".to_string(), |s| format!("{} – Silberkorn", s.name));
        if title != self.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }

        use crate::chrome::bar_margin;
        use crate::theme::{self, chrome_frame};
        // Full screen switch in progress: black only, no image at the in-between window sizes.
        if self.screen_switching(&ctx) {
            ui.painter().rect_filled(ctx.content_rect(), 0.0, egui::Color32::BLACK);
            return;
        }
        if self.fullscreen {
            // Distraction-free: only the image (Strg+F waits for no bar to take the keys later).
            self.library_ui.focus_search = false;
            egui::CentralPanel::no_frame().show(ui, |ui| self.viewer(ui));
            self.dialogs(&ctx);
            self.palette_ui(&ctx);
            self.session_dialogs(&ctx);
            self.variant_dialogs(&ctx);
            self.person_dialogs(&ctx);
            self.stack_dialogs(&ctx);
            self.merge_dialogs(&ctx);
            self.print_dialogs(&ctx);
            self.finish_frame(&ctx);
            return;
        }
        egui::Panel::top("titlebar")
            .frame(chrome_frame(egui::Margin::ZERO))
            .exact_size(crate::chrome::TITLE_BAR_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .show(ui, |ui| self.title_bar(ui));
        egui::Panel::top("toolbar").frame(chrome_frame(bar_margin())).show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status").frame(chrome_frame(egui::Margin::symmetric(10, 3))).show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("tabrail").frame(chrome_frame(egui::Margin::symmetric(2, 2))).resizable(false).exact_size(66.0).show(ui, |ui| self.tab_rail(ui));
        egui::Panel::left("tools")
            .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(egui::Margin { left: 8, right: 6, top: 0, bottom: 0 }))
            .resizable(true)
            .default_size(340.0)
            .size_range(280.0..=560.0)
            .show(ui, |ui| {
                // Too wide content (a long lens name) must not widen the panel; only dragging
                // its edge does. The child is not counted in the panel's size, its rect is.
                let rect = ui.available_rect_before_wrap();
                let mut content = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(*ui.layout()));
                content.set_clip_rect(rect.intersect(ui.clip_rect()));
                self.tool_panel(&mut content);
                ui.advance_cursor_after_rect(rect);
            });
        let grid = self.grid_view;
        self.side_column_shown = self.side_column_wanted(grid);
        if self.side_column_shown {
            egui::Panel::right("side_column")
                .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(egui::Margin { left: 8, right: 8, top: 0, bottom: 0 }))
                .resizable(false)
                .exact_size(crate::side_column::WIDTH)
                .show(ui, |ui| self.side_column(ui));
        }
        egui::Panel::top("library_bar")
            .frame(egui::Frame::new().fill(theme::BROWSER).inner_margin(egui::Margin::symmetric(12, 0)))
            .show_separator_line(true)
            .show(ui, |ui| self.library_bar(ui));
        let filmstrip = !grid && self.show_filmstrip && !self.entries.is_empty();
        // Coming from the grid (or with the strip switched on) the strip starts at the image.
        if filmstrip && !self.filmstrip_shown {
            self.scroll_to_primary = true;
        }
        self.filmstrip_shown = filmstrip;
        if filmstrip {
            egui::Panel::bottom("filmstrip")
                .frame(egui::Frame::new().fill(theme::BROWSER).inner_margin(egui::Margin::same(6)))
                .resizable(true)
                .default_size(150.0)
                .min_size(100.0)
                .show(ui, |ui| self.filmstrip(ui));
        }
        egui::CentralPanel::no_frame().show(ui, |ui| {
            if grid {
                self.grid(ui);
            } else if self.viewer_detached() {
                self.viewer_preview(ui);
            } else {
                self.viewer(ui);
            }
        });
        self.show_viewer_window(&ctx);
        crate::chrome::resize_edges(ui);
        self.dialogs(&ctx);
        self.palette_ui(&ctx);
        self.session_dialogs(&ctx);
        self.variant_dialogs(&ctx);
        self.person_dialogs(&ctx);
        self.stack_dialogs(&ctx);
        self.merge_dialogs(&ctx);
        self.print_dialogs(&ctx);
        self.finish_frame(&ctx);
    }

}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        if crate::guard::catch(|| self.draw_frame(ui, frame)).is_err() {
            self.frame_panicked(ui.ctx());
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // A panic in these must not keep the settings from being saved.
        let _ = crate::guard::catch(|| self.end_viewer_tools());
        let _ = crate::guard::catch(|| self.commit_and_save());
        self.save_settings();
        // Its process runs from the program file an update replaces.
        sk_ai::worker::shutdown();
        self.install_update_on_exit();
        crate::guard::mark_clean_exit();
    }
}

/// The cursor of an image tool, but only while the pointer is on the image or drags there: over
/// the buttons of the bar or the panels the hand or arrow comes back.
pub(crate) fn tool_cursor(ui: &egui::Ui, response: &egui::Response, icon: egui::CursorIcon) {
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(icon);
    }
}

/// Everything clickable shows the hand under the pointer (egui only does that for buttons, and
/// only when asked), unless a widget chose its own cursor. Widgets that are dragged (sliders,
/// the image, the curve) set theirs themselves.
pub(crate) fn hover_cursor(ctx: &egui::Context) {
    if ctx.output(|o| o.cursor_icon) != egui::CursorIcon::Default {
        return;
    }
    let (hit, hovered) = ctx.viewport(|v| (v.hits.click, v.interact_widgets.hovered.clone()));
    if let Some(w) = hit
        && w.enabled
        && w.sense.senses_click()
        && !w.sense.senses_drag()
        && hovered.contains(&w.id)
    {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}
