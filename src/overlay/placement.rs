use anyhow::{Context, Result};
use smithay_client_toolkit::{
    delegate_output, delegate_registry,
    output::{OutputData, OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
};
use wayland_client::{
    globals::registry_queue_init, protocol::wl_output, Connection, Proxy, QueueHandle,
};

use crate::constants::CONTROL_BAR_HEIGHT;
use crate::types::Region;

use super::PREVIEW_GAP;

/// Minimum free vertical room (px) needed to park the overlay above/below the
/// region: the control bar plus a sliver of preview.
const MIN_VERTICAL_ROOM: i64 = CONTROL_BAR_HEIGHT as i64 + 48;

/// Output geometry in global compositor coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OutputRect {
    pub(crate) id: u32,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl OutputRect {
    fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    fn contains_point(self, x: i64, y: i64) -> bool {
        let left = i64::from(self.x);
        let top = i64::from(self.y);
        let right = i64::from(self.right());
        let bottom = i64::from(self.bottom());
        x >= left && x < right && y >= top && y < bottom
    }

    fn distance_squared_to_point(self, x: i64, y: i64) -> i128 {
        let left = i64::from(self.x);
        let top = i64::from(self.y);
        let right = i64::from(self.right());
        let bottom = i64::from(self.bottom());

        let dx = if x < left {
            left - x
        } else if x >= right {
            x - right + 1
        } else {
            0
        };

        let dy = if y < top {
            top - y
        } else if y >= bottom {
            y - bottom + 1
        } else {
            0
        };

        let dx = i128::from(dx);
        let dy = i128::from(dy);
        dx * dx + dy * dy
    }
}

fn i64_to_i32_saturating(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn output_rect_from_info(info: &smithay_client_toolkit::output::OutputInfo) -> Option<OutputRect> {
    let (fallback_width, fallback_height) = info
        .modes
        .iter()
        .find(|mode| mode.current)
        .or_else(|| info.modes.first())
        .map(|mode| mode.dimensions)
        .unwrap_or((0, 0));

    let (width, height) = info
        .logical_size
        .unwrap_or((fallback_width, fallback_height));
    if width <= 0 || height <= 0 {
        return None;
    }

    let (x, y) = info.logical_position.unwrap_or(info.location);

    Some(OutputRect {
        id: info.id,
        x,
        y,
        width,
        height,
    })
}

fn output_id(output: &wl_output::WlOutput) -> Option<u32> {
    output
        .data::<OutputData>()
        .map(|data| data.with_output_info(|info| info.id))
}

pub(crate) fn find_output_by_id(
    output_state: &OutputState,
    id: u32,
) -> Option<wl_output::WlOutput> {
    output_state
        .outputs()
        .find(|output| output_id(output) == Some(id))
}

pub(crate) fn select_output_for_region(
    region: &Region,
    outputs: &[OutputRect],
) -> Option<OutputRect> {
    if outputs.is_empty() {
        return None;
    }

    let center_x = i64::from(region.x).saturating_add(i64::from(region.w) / 2);
    let center_y = i64::from(region.y).saturating_add(i64::from(region.h) / 2);

    if let Some(output) = outputs
        .iter()
        .copied()
        .find(|output| output.contains_point(center_x, center_y))
    {
        return Some(output);
    }

    outputs
        .iter()
        .copied()
        .min_by_key(|output| output.distance_squared_to_point(center_x, center_y))
}

fn compute_preview_margin_left(region: &Region, preview_width: u32, outputs: &[OutputRect]) -> i32 {
    let preview_width = preview_width.max(1);
    let preview_width_i64 = i64::from(preview_width);
    let right_candidate = i64::from(region.x)
        .saturating_add(i64::from(region.w))
        .saturating_add(i64::from(PREVIEW_GAP));

    let Some(output) = select_output_for_region(region, outputs) else {
        return i64_to_i32_saturating(right_candidate);
    };

    let output_left = i64::from(output.x);
    let output_right = i64::from(output.right());

    if right_candidate.saturating_add(preview_width_i64) <= output_right {
        return i64_to_i32_saturating(right_candidate);
    }

    let left_candidate = i64::from(region.x)
        .saturating_sub(i64::from(PREVIEW_GAP))
        .saturating_sub(preview_width_i64);

    if left_candidate >= output_left {
        return i64_to_i32_saturating(left_candidate);
    }

    let max_left = output_right.saturating_sub(preview_width_i64);
    let clamped = if max_left < output_left {
        output_left
    } else {
        right_candidate.clamp(output_left, max_left)
    };
    i64_to_i32_saturating(clamped)
}

/// Computes layer-shell margins using the selected output as coordinate origin.
pub(crate) fn compute_layer_margins(
    region: &Region,
    preview_width: u32,
    outputs: &[OutputRect],
) -> (i32, i32) {
    let left_global = compute_preview_margin_left(region, preview_width, outputs);
    if let Some(output) = select_output_for_region(region, outputs) {
        (
            region.y.saturating_sub(output.y),
            left_global.saturating_sub(output.x),
        )
    } else {
        (region.y, left_global)
    }
}

/// Where the preview/control overlay goes and how tall it may grow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OverlayPlacement {
    pub(crate) margin_top: i32,
    pub(crate) margin_left: i32,
    pub(crate) max_height: u32,
}

/// Picks a spot for the overlay that does not cover the captured region, so
/// the buttons never show up in the screenshot frames.
///
/// Order of preference: right of the region, left of it, below it, above it.
/// Returns `None` when the region leaves no room on any side (e.g. it fills
/// the whole output): the panel is then not shown at all, because drawing it
/// over the region would put the buttons into the captured frames.
pub(crate) fn compute_overlay_placement(
    region: &Region,
    preview_width: u32,
    outputs: &[OutputRect],
) -> Option<OverlayPlacement> {
    let (margin_top, margin_left) = compute_layer_margins(region, preview_width, outputs);
    let side = OverlayPlacement {
        margin_top,
        margin_left,
        max_height: region.h,
    };
    // Unknown output geometry: keep the old side placement.
    let Some(output) = select_output_for_region(region, outputs) else {
        return Some(side);
    };

    let width = i64::from(preview_width.max(1));
    let region_left = i64::from(region.x);
    let region_right = region_left.saturating_add(i64::from(region.w));
    let region_top = i64::from(region.y);
    let region_bottom = region_top.saturating_add(i64::from(region.h));

    // The side placement is fine as long as it does not overlap horizontally.
    let side_left = i64::from(margin_left).saturating_add(i64::from(output.x));
    if side_left >= region_right || side_left.saturating_add(width) <= region_left {
        return Some(side);
    }

    let out_left = i64::from(output.x);
    let out_right = i64::from(output.right());
    let out_top = i64::from(output.y);
    let out_bottom = i64::from(output.bottom());
    let gap = i64::from(PREVIEW_GAP);

    // Line the overlay up with the region's left edge, kept on the output.
    let max_left = out_right.saturating_sub(width).max(out_left);
    let left = region_left.clamp(out_left, max_left);
    let vertical_left = i64_to_i32_saturating(left - out_left);

    let below_room = out_bottom - region_bottom.saturating_add(gap);
    if below_room >= MIN_VERTICAL_ROOM {
        return Some(OverlayPlacement {
            margin_top: i64_to_i32_saturating(region_bottom + gap - out_top),
            margin_left: vertical_left,
            max_height: below_room.min(i64::from(region.h)) as u32,
        });
    }

    let above_room = region_top - gap - out_top;
    if above_room >= MIN_VERTICAL_ROOM {
        let max_height = above_room.min(i64::from(region.h));
        return Some(OverlayPlacement {
            margin_top: i64_to_i32_saturating(above_room - max_height),
            margin_left: vertical_left,
            max_height: max_height as u32,
        });
    }

    // No free space anywhere around the region: do not show the panel.
    None
}

pub(crate) fn output_rects_from_state(output_state: &OutputState) -> Vec<OutputRect> {
    output_state
        .outputs()
        .filter_map(|output| output_state.info(&output))
        .filter_map(|info| output_rect_from_info(&info))
        .collect()
}

struct OutputProbe {
    registry_state: RegistryState,
    output_state: OutputState,
}

impl OutputHandler for OutputProbe {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

delegate_output!(OutputProbe);
delegate_registry!(OutputProbe);

impl ProvidesRegistryState for OutputProbe {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers!(OutputState);
}

/// Probes output geometry from a fresh Wayland connection.
pub(crate) fn probe_output_rects() -> Result<Vec<OutputRect>> {
    let conn =
        Connection::connect_to_env().context("failed to connect to Wayland for output probe")?;
    let (globals, mut event_queue) =
        registry_queue_init(&conn).context("failed to init Wayland registry for output probe")?;
    let qh = event_queue.handle();

    let mut output_probe = OutputProbe {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
    };

    event_queue
        .roundtrip(&mut output_probe)
        .context("failed to gather output geometry")?;

    Ok(output_rects_from_state(&output_probe.output_state))
}

#[cfg(test)]
mod tests {
    use super::{compute_overlay_placement, compute_preview_margin_left, OutputRect, PREVIEW_GAP};
    use crate::types::Region;

    fn region(x: i32, y: i32, w: u32, h: u32) -> Region {
        Region {
            raw: String::new(),
            x,
            y,
            w,
            h,
        }
    }

    fn output(x: i32, y: i32, width: i32, height: i32) -> OutputRect {
        OutputRect {
            id: 0,
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn places_preview_to_right_when_space_available() {
        let outputs = [output(0, 0, 1920, 1080)];
        let region = region(200, 100, 400, 300);

        let left = compute_preview_margin_left(&region, 280, &outputs);

        assert_eq!(left, 200 + 400 + PREVIEW_GAP);
    }

    #[test]
    fn moves_preview_to_left_when_right_side_overflows() {
        let outputs = [output(0, 0, 1920, 1080)];
        let region = region(1700, 100, 200, 300);

        let left = compute_preview_margin_left(&region, 280, &outputs);

        assert_eq!(left, 1700 - PREVIEW_GAP - 280);
    }

    #[test]
    fn clamps_preview_when_neither_side_fits() {
        let outputs = [output(0, 0, 800, 600)];
        let region = region(300, 120, 200, 250);

        let left = compute_preview_margin_left(&region, 700, &outputs);

        assert_eq!(left, 100);
    }

    #[test]
    fn chooses_output_containing_region_center() {
        let outputs = [output(0, 0, 1920, 1080), output(1920, 0, 1920, 1080)];
        let region = region(3600, 100, 200, 300);

        let left = compute_preview_margin_left(&region, 400, &outputs);

        assert_eq!(left, 3600 - PREVIEW_GAP - 400);
    }

    #[test]
    fn full_width_region_puts_overlay_below_instead_of_on_top() {
        let outputs = [output(0, 0, 1920, 1080)];
        let region = region(0, 0, 1920, 600);

        let placement = compute_overlay_placement(&region, 280, &outputs).unwrap();

        assert_eq!(placement.margin_top, 600 + PREVIEW_GAP);
        assert_eq!(placement.margin_left, 0);
        assert!(placement.max_height as i32 <= 1080 - 600 - PREVIEW_GAP);
    }

    #[test]
    fn full_width_region_near_bottom_puts_overlay_above() {
        let outputs = [output(0, 0, 1920, 1080)];
        let region = region(0, 500, 1920, 560);

        let placement = compute_overlay_placement(&region, 280, &outputs).unwrap();

        assert_eq!(placement.margin_top, 0);
        assert_eq!(placement.max_height as i32, 500 - PREVIEW_GAP);
    }

    #[test]
    fn fullscreen_region_has_no_free_space_so_no_panel() {
        let outputs = [output(0, 0, 1920, 1080)];
        let region = region(0, 0, 1920, 1080);

        assert!(compute_overlay_placement(&region, 280, &outputs).is_none());
    }

    #[test]
    fn side_placement_is_kept_when_it_fits() {
        let outputs = [output(0, 0, 1920, 1080)];
        let region = region(200, 100, 400, 300);

        let placement = compute_overlay_placement(&region, 280, &outputs).unwrap();

        assert_eq!(placement.margin_left, 200 + 400 + PREVIEW_GAP);
        assert_eq!(placement.margin_top, 100);
        assert_eq!(placement.max_height, 300);
    }

    #[test]
    fn falls_back_to_right_side_without_outputs() {
        let region = region(50, 60, 120, 220);

        let left = compute_preview_margin_left(&region, 300, &[]);

        assert_eq!(left, 50 + 120 + PREVIEW_GAP);
    }
}
