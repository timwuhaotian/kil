//! A pane that is settling into place is laid out at the box it lands in and slides there at
//! paint time (`DESIGN.md` §6.3): a moving split moves nothing through layout, so a terminal's
//! shaped rows and a cached pane's cached frame hold still while the divider sweeps.

use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, ContentMask, Element, ElementId, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Point, Window, point, px, size,
};

/// The clip mask and shift of one pane, computed from its stage bounds for one frame.
type Frame = Rc<dyn Fn(Bounds<Pixels>) -> (ContentMask<Pixels>, Point<Pixels>)>;

/// Paints and hit-tests `child` in the half of a split that the divider gives it, slid along
/// with the divider. Its layout box never moves.
pub struct Slide {
    child: AnyElement,
    frame: Frame,
}

/// `child` laid out at the box it lands in, sliding to the divider while `divider` sweeps toward
/// `landing` (ratios along `horizontal` within the stage). `first` holds the near half and never
/// moves; `second` holds the far half and follows the divider.
pub fn slide(
    child: impl IntoElement,
    horizontal: bool,
    divider: f32,
    landing: f32,
    first: bool,
) -> Slide {
    Slide {
        child: child.into_any_element(),
        frame: Rc::new(move |bounds| frame(bounds, horizontal, divider, landing, first)),
    }
}

impl IntoElement for Slide {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Slide {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        // The mask clips the pane to its half of the split, the shift slides it to the divider,
        // and hitboxes pick both up: the halves meet at the divider under the pointer as well.
        let (mask, offset) = (self.frame)(bounds);
        window.with_content_mask(Some(mask), |window| {
            window.with_element_offset(offset, |window| {
                let _ = self.child.prepaint(window, cx);
            });
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        &mut (): &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Paint reuses the bounds prepaint slid to, so only the mask is needed here.
        let (mask, _) = (self.frame)(bounds);
        window.with_content_mask(Some(mask), |window| {
            self.child.paint(window, cx);
        });
    }
}

/// The clip mask and shift of one pane within `bounds`, its stage: `first` shows the half from
/// the stage's near edge to the divider and `second` the rest. Only `second` shifts, from the
/// box it lands in to where the divider is now.
fn frame(
    bounds: Bounds<Pixels>,
    horizontal: bool,
    divider: f32,
    landing: f32,
    first: bool,
) -> (ContentMask<Pixels>, Point<Pixels>) {
    let (origin, extent) = if horizontal {
        (bounds.origin.x, bounds.size.width)
    } else {
        (bounds.origin.y, bounds.size.height)
    };
    let cut = origin + extent * divider;
    let (from, to) = if first {
        (origin, cut)
    } else {
        (cut, origin + extent)
    };
    let mask = if horizontal {
        Bounds {
            origin: point(from, bounds.origin.y),
            size: size(to - from, bounds.size.height),
        }
    } else {
        Bounds {
            origin: point(bounds.origin.x, from),
            size: size(bounds.size.width, to - from),
        }
    };
    let shift = extent * (divider - landing);
    let offset = if first {
        point(px(0.), px(0.))
    } else if horizontal {
        point(shift, px(0.))
    } else {
        point(px(0.), shift)
    };
    (ContentMask { bounds: mask }, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage() -> Bounds<Pixels> {
        Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(200.), px(100.)),
        }
    }

    #[test]
    fn halves_should_meet_at_the_divider() {
        let (near, _) = frame(stage(), true, 0.25, 0.5, true);
        let (far, _) = frame(stage(), true, 0.25, 0.5, false);
        assert_eq!(near.bounds.origin.x, px(10.));
        assert_eq!(near.bounds.size.width, px(50.));
        assert_eq!(far.bounds.origin.x, px(60.));
        assert_eq!(far.bounds.size.width, px(150.));

        let (near, _) = frame(stage(), false, 0.25, 0.5, true);
        let (far, _) = frame(stage(), false, 0.25, 0.5, false);
        assert_eq!(near.bounds.origin.y, px(20.));
        assert_eq!(near.bounds.size.height, px(25.));
        assert_eq!(far.bounds.origin.y, px(45.));
        assert_eq!(far.bounds.size.height, px(75.));
    }

    #[test]
    fn halves_should_tile_the_stage_at_any_divider() {
        for divider in [0., 0.25, 0.75, 1.] {
            let (near, _) = frame(stage(), true, divider, 0.5, true);
            let (far, _) = frame(stage(), true, divider, 0.5, false);
            assert_eq!(
                near.bounds.origin.x + near.bounds.size.width,
                far.bounds.origin.x
            );
            assert_eq!(
                far.bounds.origin.x + far.bounds.size.width,
                stage().origin.x + stage().size.width
            );
        }
    }

    #[test]
    fn second_should_slide_from_where_it_lands_to_the_divider() {
        let (_, offset) = frame(stage(), true, 0.25, 0.5, false);
        assert_eq!(offset, point(px(-50.), px(0.)));
        let (_, offset) = frame(stage(), true, 0.75, 0.5, false);
        assert_eq!(offset, point(px(50.), px(0.)));
        // A pane closing into the far edge slides its whole share past the divider.
        let (_, offset) = frame(stage(), false, 0.75, 1., false);
        assert_eq!(offset, point(px(0.), px(-25.)));
    }

    #[test]
    fn first_should_not_slide() {
        let (_, offset) = frame(stage(), true, 0.25, 0., true);
        assert_eq!(offset, point(px(0.), px(0.)));
    }
}
