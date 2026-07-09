use std::mem::MaybeUninit;
use std::ptr::{null, null_mut};

use anyhow::{Context, Result, bail};
use gpui::{
    App, Bounds, Font, FontStyle, FontWeight, Hsla, Pixels, Point, Rgba, SharedString,
    StrikethroughStyle, TextRun, UnderlineStyle, Window, fill, point, px, size,
};

use super::pty::Pty;
use super::settings::Settings;
use super::{libghostty, libghostty_check, libghostty_sized};

const DEFAULT_FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT_MULTIPLIER: f32 = 1.2;

pub(crate) struct Gui {
    render_state: libghostty::GhosttyRenderState,
    render_state_row_iterator: libghostty::GhosttyRenderStateRowIterator,
    render_state_row_cells: libghostty::GhosttyRenderStateRowCells,
    font_family: SharedString,
    font_size: Pixels,
    line_height: Pixels,
    metrics: Option<Metrics>,
}

#[derive(Clone, Copy)]
pub(crate) struct Metrics {
    pub(crate) cell_width: Pixels,
    pub(crate) cell_height: Pixels,
    font_size: Pixels,
}

/// A contiguous run of cells in a row sharing identical text styling,
/// shaped and painted as a single line.
struct Segment {
    start_x: u16,
    cells: u16,
    text: String,
    style: SegmentStyle,
}

/// The subset of cell styling that affects shaped text,
/// used to decide whether adjacent cells can share a segment.
#[derive(PartialEq)]
struct SegmentStyle {
    color: Hsla,
    bold: bool,
    italic: bool,
    overline: bool,
    strikethrough: bool,
    underline: libghostty::GhosttySgrUnderline,
}

impl Gui {
    pub(crate) fn new(settings: &Settings) -> Result<Self> {
        let mut render_state: libghostty::GhosttyRenderState = null_mut();
        libghostty_check!(
            libghostty::ghostty_render_state_new(null(), &mut render_state),
            "ghostty_render_state_new"
        );

        let mut render_state_row_iterator: libghostty::GhosttyRenderStateRowIterator = null_mut();
        libghostty_check!(
            libghostty::ghostty_render_state_row_iterator_new(
                null(),
                &mut render_state_row_iterator,
            ),
            "ghostty_render_state_row_iterator_new"
        );

        let mut render_state_row_cells: libghostty::GhosttyRenderStateRowCells = null_mut();
        libghostty_check!(
            libghostty::ghostty_render_state_row_cells_new(null(), &mut render_state_row_cells),
            "ghostty_render_state_row_cells_new"
        );

        let (font_family, font_size) = parse_font_description(&settings.font);
        let line_height = px((f32::from(font_size) * LINE_HEIGHT_MULTIPLIER).ceil());

        Ok(Self {
            render_state,
            render_state_row_iterator,
            render_state_row_cells,
            font_family,
            font_size,
            line_height,
            metrics: None,
        })
    }
}

impl Drop for Gui {
    fn drop(&mut self) {
        unsafe {
            libghostty::ghostty_render_state_row_cells_free(self.render_state_row_cells);
            libghostty::ghostty_render_state_row_iterator_free(self.render_state_row_iterator);
            libghostty::ghostty_render_state_free(self.render_state);
        }
    }
}

impl Gui {
    /// Cell metrics derived from the configured font, measured once.
    pub(crate) fn metrics(&mut self, window: &mut Window) -> Metrics {
        if let Some(metrics) = self.metrics {
            return metrics;
        }

        let run = TextRun {
            len: 1,
            font: self.font(),
            color: window.text_style().color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let cell_width = window
            .text_system()
            .shape_line("M".into(), self.font_size, &[run], None)
            .width;
        let metrics = Metrics {
            cell_width,
            cell_height: self.line_height,
            font_size: self.font_size,
        };
        self.metrics = Some(metrics);
        metrics
    }

    pub(crate) fn paint(
        &mut self,
        pty: &Pty,
        bounds: Bounds<Pixels>,
        metrics: Metrics,
        background_opacity: f32,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        libghostty_check!(
            libghostty::ghostty_render_state_update(self.render_state, pty.terminal),
            "ghostty_render_state_update"
        );

        let mut colors = libghostty_sized!(libghostty::GhosttyRenderStateColors);
        libghostty_check!(
            libghostty::ghostty_render_state_colors_get(self.render_state, &mut colors),
            "ghostty_render_state_colors_get"
        );

        let origin = grid_origin(
            bounds,
            metrics.cell_width,
            metrics.cell_height,
            pty.columns(),
            pty.rows(),
        );

        // Every cell paints exactly one background so that all backgrounds,
        // default or not, share the same opacity; the padding around the
        // centered grid is filled separately here.
        let grid_size = size(
            metrics.cell_width * f32::from(pty.columns()),
            metrics.cell_height * f32::from(pty.rows()),
        );
        let background = rgba(colors.background, background_opacity);
        let top = origin.y - bounds.top();
        let bottom = bounds.bottom() - origin.y - grid_size.height;
        window.paint_quad(fill(
            Bounds::new(bounds.origin, size(bounds.size.width, top)),
            background,
        ));
        window.paint_quad(fill(
            Bounds::new(
                point(bounds.left(), origin.y + grid_size.height),
                size(bounds.size.width, bottom),
            ),
            background,
        ));
        window.paint_quad(fill(
            Bounds::new(
                point(bounds.left(), origin.y),
                size(origin.x - bounds.left(), grid_size.height),
            ),
            background,
        ));
        window.paint_quad(fill(
            Bounds::new(
                point(origin.x + grid_size.width, origin.y),
                size(
                    bounds.right() - origin.x - grid_size.width,
                    grid_size.height,
                ),
            ),
            background,
        ));

        self.paint_rows(origin, &metrics, background_opacity, &colors, window, cx)?;
        self.paint_cursor(origin, &metrics, &colors, window)
    }

    fn paint_rows(
        &mut self,
        origin: Point<Pixels>,
        metrics: &Metrics,
        background_opacity: f32,
        colors: &libghostty::GhosttyRenderStateColors,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        libghostty_check!(
            libghostty::ghostty_render_state_get(
                self.render_state,
                libghostty::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&mut self.render_state_row_iterator
                    as *mut libghostty::GhosttyRenderStateRowIterator)
                    .cast(),
            ),
            "ghostty_render_state_get(ROW_ITERATOR)"
        );

        let mut y = 0;
        while unsafe {
            libghostty::ghostty_render_state_row_iterator_next(self.render_state_row_iterator)
        } {
            self.paint_row(y, origin, metrics, background_opacity, colors, window, cx)?;
            y += 1;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_row(
        &mut self,
        y: u16,
        origin: Point<Pixels>,
        metrics: &Metrics,
        background_opacity: f32,
        colors: &libghostty::GhosttyRenderStateColors,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        libghostty_check!(
            libghostty::ghostty_render_state_row_get(
                self.render_state_row_iterator,
                libghostty::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                (&mut self.render_state_row_cells as *mut libghostty::GhosttyRenderStateRowCells)
                    .cast(),
            ),
            "ghostty_render_state_row_get(CELLS)"
        );
        let selection = self.row_selection()?;

        let row_origin = point(origin.x, origin.y + metrics.cell_height * f32::from(y));
        let mut background_run: Option<(u16, Rgba)> = None;
        let mut segment: Option<Segment> = None;
        // Backgrounds paint as the cells stream in, but text is deferred to
        // the end of the row so a background run spanning several segments
        // cannot paint over segments that finished before it.
        let mut segments: Vec<Segment> = Vec::new();
        let mut grapheme = vec![0; 64];

        let mut x: u16 = 0;
        while unsafe {
            libghostty::ghostty_render_state_row_cells_next(self.render_state_row_cells)
        } {
            let mut style = libghostty_sized!(libghostty::GhosttyStyle);
            libghostty_check!(
                libghostty::ghostty_render_state_row_cells_get(
                    self.render_state_row_cells,
                    libghostty::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                    (&mut style as *mut libghostty::GhosttyStyle).cast(),
                ),
                "ghostty_render_state_row_cells_get(STYLE)"
            );

            let mut foreground = colors.foreground;
            if let Some(color) = self.cell_color(
                libghostty::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR,
            )? {
                foreground = color;
            }
            let mut background = self.cell_color(
                libghostty::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR,
            )?;

            // Selected cells render as inverse video, matching Ghostty's default.
            let selected =
                selection.is_some_and(|selection| x >= selection.start_x && x <= selection.end_x);
            if style.inverse != selected {
                let inverted = foreground;
                foreground = background.unwrap_or(colors.background);
                background = Some(inverted);
            }

            let background = background.unwrap_or(colors.background);

            // Faint text dims toward the background; text stays fully opaque.
            if style.faint {
                foreground = blend(foreground, background);
            }

            let background = rgba(background, background_opacity);
            if background_run.map(|(_, color)| color) != Some(background) {
                paint_background_run(background_run, x, row_origin, metrics, window);
                background_run = Some((x, background));
            }

            let text = if style.invisible {
                ""
            } else {
                self.cell_text(&mut grapheme)?
            };
            let style = SegmentStyle {
                color: Hsla::from(rgba(foreground, 1.0)),
                bold: style.bold,
                italic: style.italic,
                overline: style.overline,
                strikethrough: style.strikethrough,
                underline: style.underline as libghostty::GhosttySgrUnderline,
            };

            match &mut segment {
                Some(current) if !text.is_empty() && current.style == style => {
                    current.text.push_str(text);
                    current.cells += 1;
                }
                _ => {
                    if let Some(finished) = segment.take() {
                        segments.push(finished);
                    }
                    if !text.is_empty() {
                        segment = Some(Segment {
                            start_x: x,
                            cells: 1,
                            text: text.to_string(),
                            style,
                        });
                    }
                }
            }

            x += 1;
        }

        paint_background_run(background_run, x, row_origin, metrics, window);
        segments.extend(segment.take());
        for segment in segments {
            self.paint_segment(segment, row_origin, metrics, window, cx)?;
        }

        Ok(())
    }

    fn row_selection(&self) -> Result<Option<libghostty::GhosttyRenderStateRowSelection>> {
        let mut selection = libghostty_sized!(libghostty::GhosttyRenderStateRowSelection);
        let result = unsafe {
            libghostty::ghostty_render_state_row_get(
                self.render_state_row_iterator,
                libghostty::GhosttyRenderStateRowData_GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION,
                (&mut selection as *mut libghostty::GhosttyRenderStateRowSelection).cast(),
            )
        };

        if result == libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            Ok(Some(selection))
        } else if result == libghostty::GhosttyResult_GHOSTTY_NO_VALUE {
            Ok(None)
        } else {
            bail!("ghostty_render_state_row_get(SELECTION) failed: {result}");
        }
    }

    fn paint_segment(
        &self,
        segment: Segment,
        row_origin: Point<Pixels>,
        metrics: &Metrics,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<()> {
        let origin = point(
            row_origin.x + metrics.cell_width * f32::from(segment.start_x),
            row_origin.y,
        );
        let style = segment.style;

        if style.overline {
            window.paint_quad(fill(
                Bounds::new(
                    origin,
                    size(metrics.cell_width * f32::from(segment.cells), px(1.0)),
                ),
                style.color,
            ));
        }

        let mut font = self.font();
        if style.bold {
            font.weight = FontWeight::BOLD;
        }
        if style.italic {
            font.style = FontStyle::Italic;
        }

        let run = TextRun {
            len: segment.text.len(),
            font,
            color: style.color,
            background_color: None,
            underline: underline(style.underline, style.color),
            strikethrough: strikethrough(style.strikethrough, style.color),
        };
        let line =
            window
                .text_system()
                .shape_line(segment.text.into(), metrics.font_size, &[run], None);
        line.paint(origin, metrics.cell_height, window, cx)
            .context("Error painting terminal text")
    }

    fn paint_cursor(
        &self,
        grid_origin: Point<Pixels>,
        metrics: &Metrics,
        colors: &libghostty::GhosttyRenderStateColors,
        window: &mut Window,
    ) -> Result<()> {
        let visible: bool = self.render_state_get(
            libghostty::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR_VISIBLE,
            "ghostty_render_state_get(CURSOR_VISIBLE)",
        )?;
        let in_viewport: bool = self.render_state_get(
            libghostty::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_HAS_VALUE,
            "ghostty_render_state_get(CURSOR_VIEWPORT_HAS_VALUE)",
        )?;

        if !visible || !in_viewport {
            return Ok(());
        }

        let x: u16 = self.render_state_get(
            libghostty::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_X,
            "ghostty_render_state_get(CURSOR_VIEWPORT_X)",
        )?;
        let y: u16 = self.render_state_get(
            libghostty::GhosttyRenderStateData_GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_Y,
            "ghostty_render_state_get(CURSOR_VIEWPORT_Y)",
        )?;
        let color = if colors.cursor_has_value {
            colors.cursor
        } else {
            colors.foreground
        };
        window.paint_quad(fill(
            Bounds::new(
                point(
                    grid_origin.x + metrics.cell_width * x as f32,
                    grid_origin.y + metrics.cell_height * y as f32,
                ),
                size(metrics.cell_width, metrics.cell_height),
            ),
            rgba(color, 0.5),
        ));

        Ok(())
    }

    /// Read the current cell's grapheme text into `scratch` and return it.
    fn cell_text<'a>(&self, scratch: &'a mut Vec<u8>) -> Result<&'a str> {
        let mut buffer = libghostty::GhosttyBuffer {
            ptr: scratch.as_mut_ptr(),
            cap: scratch.len(),
            len: 0,
        };

        let mut result = unsafe {
            libghostty::ghostty_render_state_row_cells_get(
                self.render_state_row_cells,
                libghostty::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                (&mut buffer as *mut libghostty::GhosttyBuffer).cast(),
            )
        };

        if result == libghostty::GhosttyResult_GHOSTTY_OUT_OF_SPACE {
            scratch.resize(buffer.len, 0);
            buffer = libghostty::GhosttyBuffer {
                ptr: scratch.as_mut_ptr(),
                cap: scratch.len(),
                len: 0,
            };
            result = unsafe {
                libghostty::ghostty_render_state_row_cells_get(
                    self.render_state_row_cells,
                    libghostty::GhosttyRenderStateRowCellsData_GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                    (&mut buffer as *mut libghostty::GhosttyBuffer).cast(),
                )
            };
        }
        if result != libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            bail!("ghostty_render_state_row_cells_get(GRAPHEMES_UTF8) failed: {result}");
        }

        str::from_utf8(&scratch[..buffer.len]).context("Error decoding cell text")
    }

    fn cell_color(
        &self,
        data: libghostty::GhosttyRenderStateRowCellsData,
    ) -> Result<Option<libghostty::GhosttyColorRgb>> {
        let mut color = libghostty::GhosttyColorRgb { r: 0, g: 0, b: 0 };
        let result = unsafe {
            libghostty::ghostty_render_state_row_cells_get(
                self.render_state_row_cells,
                data,
                (&mut color as *mut libghostty::GhosttyColorRgb).cast(),
            )
        };

        if result == libghostty::GhosttyResult_GHOSTTY_INVALID_VALUE
            || result == libghostty::GhosttyResult_GHOSTTY_NO_VALUE
        {
            Ok(None)
        } else if result == libghostty::GhosttyResult_GHOSTTY_SUCCESS {
            Ok(Some(color))
        } else {
            bail!("ghostty_render_state_row_cells_get(COLOR) failed: {result}");
        }
    }

    fn render_state_get<T>(
        &self,
        data: libghostty::GhosttyRenderStateData,
        operation: &'static str,
    ) -> Result<T> {
        let mut value = MaybeUninit::<T>::uninit();
        libghostty_check!(
            libghostty::ghostty_render_state_get(
                self.render_state,
                data,
                value.as_mut_ptr().cast(),
            ),
            operation
        );
        Ok(unsafe { value.assume_init() })
    }

    fn font(&self) -> Font {
        gpui::font(self.font_family.clone())
    }
}

/// Paint one quad covering a run of cells that share an explicit background.
fn paint_background_run(
    run: Option<(u16, Rgba)>,
    end_x: u16,
    row_origin: Point<Pixels>,
    metrics: &Metrics,
    window: &mut Window,
) {
    let Some((start_x, color)) = run else { return };
    let origin = point(
        row_origin.x + metrics.cell_width * f32::from(start_x),
        row_origin.y,
    );
    let width = metrics.cell_width * f32::from(end_x - start_x);
    window.paint_quad(fill(
        Bounds::new(origin, size(width, metrics.cell_height)),
        color,
    ));
}

/// Average two colors, used to dim faint text toward the background.
fn blend(
    a: libghostty::GhosttyColorRgb,
    b: libghostty::GhosttyColorRgb,
) -> libghostty::GhosttyColorRgb {
    libghostty::GhosttyColorRgb {
        r: a.r.midpoint(b.r),
        g: a.g.midpoint(b.g),
        b: a.b.midpoint(b.b),
    }
}

fn rgba(color: libghostty::GhosttyColorRgb, alpha: f32) -> Rgba {
    Rgba {
        r: color.r as f32 / 255.0,
        g: color.g as f32 / 255.0,
        b: color.b as f32 / 255.0,
        a: alpha,
    }
}

fn underline(underline: libghostty::GhosttySgrUnderline, color: Hsla) -> Option<UnderlineStyle> {
    (underline != libghostty::GhosttySgrUnderline_GHOSTTY_SGR_UNDERLINE_NONE).then(|| {
        UnderlineStyle {
            color: Some(color),
            thickness: if underline == libghostty::GhosttySgrUnderline_GHOSTTY_SGR_UNDERLINE_DOUBLE
            {
                px(2.0)
            } else {
                px(1.0)
            },
            wavy: underline == libghostty::GhosttySgrUnderline_GHOSTTY_SGR_UNDERLINE_CURLY,
        }
    })
}

fn strikethrough(enabled: bool, color: Hsla) -> Option<StrikethroughStyle> {
    enabled.then(|| StrikethroughStyle {
        color: Some(color),
        thickness: px(1.0),
    })
}

/// Top-left corner of the cell grid, which is centered within the bounds.
pub(crate) fn grid_origin(
    bounds: Bounds<Pixels>,
    cell_width: Pixels,
    cell_height: Pixels,
    columns: u16,
    rows: u16,
) -> Point<Pixels> {
    let grid_width = cell_width * f32::from(columns);
    let grid_height = cell_height * f32::from(rows);
    let x_offset = (f32::from(bounds.size.width - grid_width) / 2.0).max(0.0);
    let y_offset = (f32::from(bounds.size.height - grid_height) / 2.0).max(0.0);

    point(bounds.left() + px(x_offset), bounds.top() + px(y_offset))
}

fn parse_font_description(description: &str) -> (SharedString, Pixels) {
    let description = description.trim();
    let Some((family, size)) = description.rsplit_once(' ') else {
        return (font_family(description), px(DEFAULT_FONT_SIZE));
    };

    let Ok(size) = size.trim().parse::<f32>() else {
        return (font_family(description), px(DEFAULT_FONT_SIZE));
    };

    let family = family.trim();
    if family.is_empty() || !size.is_finite() || size <= 0.0 {
        return (font_family(description), px(DEFAULT_FONT_SIZE));
    }

    (font_family(family), px(size))
}

fn font_family(family: &str) -> SharedString {
    family.to_string().into()
}
