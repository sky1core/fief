#[cfg(target_os = "macos")]
use super::{PHASE_INTERVAL, STEPS};
use crate::root::RootRegion;
use gpui::{App, Bounds, BoxShadow, Corners, EntityId, Hsla, Pixels, Point, Size, Window};
use std::{
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Layer {
    Base,
    TabFade,
    SplitFind,
    Floating,
    FloatingTabFade,
    FloatingFind,
    Menu,
    Tooltip,
    DragPreview,
}

impl Layer {
    pub(super) fn spinner(region: RootRegion, floating: bool) -> Self {
        match region {
            RootRegion::TabList => Self::Menu,
            RootRegion::TabBar(_) if floating => Self::Floating,
            _ => Self::Base,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SpinnerId(EntityId, usize);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HorizontalGradient {
    pub(crate) left: Hsla,
    pub(crate) right: Hsla,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RoundedRect {
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) corners: Corners<Pixels>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Body {
    pub(crate) shape: RoundedRect,
    pub(crate) clip: Bounds<Pixels>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ShadePaint {
    Gradient {
        bounds: Bounds<Pixels>,
        colors: HorizontalGradient,
    },
    Shadow {
        shape: RoundedRect,
        offset: Point<Pixels>,
        blur_radius: Pixels,
        color: Hsla,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Shade {
    pub(crate) clip: Bounds<Pixels>,
    pub(crate) paint: ShadePaint,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Covers {
    bodies: Vec<Body>,
    shades: Vec<Shade>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Sprite {
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) clip: Bounds<Pixels>,
    pub(crate) color: u32,
    pub(crate) visible: bool,
    covers: Option<Rc<Covers>>,
}

impl Sprite {
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn bodies(&self) -> &[Body] {
        self.covers.as_deref().map_or(&[], |covers| &covers.bodies)
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn shades(&self) -> &[Shade] {
        self.covers.as_deref().map_or(&[], |covers| &covers.shades)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timing {
    pub(crate) epoch: Instant,
    pub(crate) interval: Duration,
}

#[cfg(target_os = "macos")]
impl Timing {
    pub(crate) const PERIOD: Duration = PHASE_INTERVAL.saturating_mul(STEPS as u32);

    pub(crate) fn steps(self) -> u32 {
        (Self::PERIOD.as_nanos() / self.interval.as_nanos()) as u32
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Change {
    pub(crate) id: SpinnerId,
    pub(crate) sprite: Option<Sprite>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Surface {
    pub(crate) size: Size<Pixels>,
    pub(crate) scale: f32,
    pub(crate) timing: Timing,
}

pub(crate) trait SpinnerLayers {
    fn apply(&mut self, surface: Surface, changes: &[Change]);
}

#[derive(Clone, PartialEq)]
pub(super) enum OccluderPaint {
    Body {
        corners: Corners<Pixels>,
        shadows: Option<Rc<[BoxShadow]>>,
    },
    Fade(HorizontalGradient),
}

#[derive(Clone, PartialEq)]
pub(super) struct Occluder {
    pub(super) bounds: Bounds<Pixels>,
    pub(super) clip: Bounds<Pixels>,
    pub(super) layer: Layer,
    pub(super) paint: OccluderPaint,
}

impl Occluder {
    fn collect(&self, badge: &Badge, covers: &mut Covers) {
        if self.layer <= badge.layer || !self.clip.intersects(&badge.clip) {
            return;
        }
        match &self.paint {
            OccluderPaint::Body { corners, shadows } => {
                let clip = self.clip.intersect(&badge.clip);
                if self.bounds.intersects(&clip) {
                    covers.bodies.push(Body {
                        shape: RoundedRect {
                            bounds: self.bounds,
                            corners: *corners,
                        },
                        clip,
                    });
                }
                for shadow in shadows.as_deref().unwrap_or_default() {
                    let bounds = self.bounds.dilate(shadow.spread_radius);
                    if bounds.is_empty() {
                        continue;
                    }
                    let extent = (bounds + shadow.offset).dilate(shadow.blur_radius * 3.);
                    let clip = clip.intersect(&extent);
                    if !clip.is_empty() {
                        covers.shades.push(Shade {
                            clip,
                            paint: ShadePaint::Shadow {
                                shape: RoundedRect {
                                    bounds,
                                    corners: corners.clamp_radii_for_quad_size(bounds.size),
                                },
                                offset: shadow.offset,
                                blur_radius: shadow.blur_radius,
                                color: shadow.color,
                            },
                        });
                    }
                }
            }
            OccluderPaint::Fade(colors) => {
                let clip = self.clip.intersect(&badge.clip).intersect(&self.bounds);
                if !clip.is_empty() {
                    covers.shades.push(Shade {
                        clip,
                        paint: ShadePaint::Gradient {
                            bounds: self.bounds,
                            colors: *colors,
                        },
                    });
                }
            }
        }
    }
}

pub(super) struct Badge {
    pub(super) bounds: Bounds<Pixels>,
    pub(super) clip: Bounds<Pixels>,
    pub(super) color: u32,
    pub(super) layer: Layer,
}

struct View {
    region: RootRegion,
    badges: Vec<Badge>,
    occluders: Vec<Occluder>,
}

pub(super) struct NativeSpinners {
    layers: Box<dyn SpinnerLayers>,
    views: HashMap<EntityId, View>,
    occluders: Vec<Occluder>,
    previous_occluders: Vec<Occluder>,
    ordered_occluders: Vec<Occluder>,
    dirty: bool,
    visible: bool,
    surface: Option<Surface>,
    applied: HashMap<SpinnerId, Sprite>,
    changes: Vec<Change>,
    next_sprites: HashMap<SpinnerId, Sprite>,
    covers: Covers,
}

impl NativeSpinners {
    pub(super) fn new(layers: Box<dyn SpinnerLayers>) -> Self {
        Self {
            layers,
            views: HashMap::new(),
            occluders: Vec::new(),
            previous_occluders: Vec::new(),
            ordered_occluders: Vec::new(),
            dirty: false,
            visible: false,
            surface: None,
            applied: HashMap::new(),
            changes: Vec::new(),
            next_sprites: HashMap::new(),
            covers: Covers::default(),
        }
    }

    pub(super) fn clear_view(&mut self, view: EntityId) {
        if let Some(view) = self.views.get_mut(&view) {
            view.badges.clear();
            view.occluders.clear();
            self.dirty = true;
        }
    }

    pub(super) fn retain_views(&mut self, mut mounted: impl FnMut(RootRegion, EntityId) -> bool) {
        self.views.retain(|&id, view| {
            let keep = mounted(view.region, id);
            self.dirty |= !keep;
            keep
        });
    }

    fn view(&mut self, view: EntityId, region: RootRegion) -> &mut View {
        self.dirty = true;
        self.views.entry(view).or_insert_with(|| View {
            region,
            badges: Vec::new(),
            occluders: Vec::new(),
        })
    }

    pub(super) fn record_badge(&mut self, view: EntityId, region: RootRegion, badge: Badge) {
        self.view(view, region).badges.push(badge);
    }

    pub(super) fn record_occluder(
        &mut self,
        view: EntityId,
        region: Option<RootRegion>,
        occluder: Occluder,
    ) {
        if occluder.bounds.is_empty() || occluder.clip.is_empty() {
            return;
        }
        if let Some(region) = region {
            self.view(view, region).occluders.push(occluder);
        } else {
            self.occluders.push(occluder);
        }
    }

    pub(super) fn begin_frame(&mut self) {
        std::mem::swap(&mut self.occluders, &mut self.previous_occluders);
        self.occluders.clear();
    }

    pub(super) fn hide(&mut self) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.changes.clear();
        for (&id, sprite) in &mut self.applied {
            if sprite.visible {
                sprite.visible = false;
                self.changes.push(Change {
                    id,
                    sprite: Some(sprite.clone()),
                });
            }
        }
        if !self.changes.is_empty() {
            self.layers.apply(self.surface.unwrap(), &self.changes);
        }
    }

    pub(super) fn finish_frame(
        &mut self,
        window: &Window,
        cx: &App,
        timing: Timing,
        visible: bool,
    ) {
        let surface = Surface {
            size: window.viewport_size(),
            scale: window.scale_factor(),
            timing,
        };
        let visible = visible && !window.is_inspector_picking(cx);
        let covers_changed = self.dirty || self.occluders != self.previous_occluders;
        if !covers_changed && self.visible == visible && self.surface == Some(surface) {
            return;
        }
        if covers_changed {
            self.ordered_occluders.clear();
            self.ordered_occluders.extend(
                self.occluders
                    .iter()
                    .chain(self.views.values().flat_map(|view| &view.occluders))
                    .cloned(),
            );
            self.ordered_occluders.sort_by_key(|cover| cover.layer);
        }
        self.dirty = false;
        self.visible = visible;
        self.next_sprites.clear();
        for (&id, view) in &self.views {
            for (index, badge) in view.badges.iter().enumerate() {
                let id = SpinnerId(id, index);
                let old = self.applied.get(&id);
                if !visible && old.is_none() {
                    continue;
                }
                self.covers.bodies.clear();
                self.covers.shades.clear();
                for cover in &self.ordered_occluders {
                    cover.collect(badge, &mut self.covers);
                }
                let covers = if self.covers.bodies.is_empty() && self.covers.shades.is_empty() {
                    None
                } else if let Some(covers) = old
                    .and_then(|sprite| sprite.covers.as_ref())
                    .filter(|covers| covers.as_ref() == &self.covers)
                {
                    Some(covers.clone())
                } else {
                    Some(Rc::new(self.covers.clone()))
                };
                self.next_sprites.insert(
                    id,
                    Sprite {
                        bounds: badge.bounds,
                        clip: badge.clip,
                        color: badge.color,
                        visible,
                        covers,
                    },
                );
            }
        }
        self.views
            .retain(|_, view| !view.badges.is_empty() || !view.occluders.is_empty());
        self.changes.clear();
        for (&id, sprite) in &self.next_sprites {
            if self.applied.get(&id) != Some(sprite) {
                self.changes.push(Change {
                    id,
                    sprite: Some(sprite.clone()),
                });
            }
        }
        for &id in self.applied.keys() {
            if !self.next_sprites.contains_key(&id) {
                self.changes.push(Change { id, sprite: None });
            }
        }
        if !self.changes.is_empty()
            || (!self.next_sprites.is_empty() && self.surface != Some(surface))
        {
            self.layers.apply(surface, &self.changes);
        }
        self.surface = Some(surface);
        std::mem::swap(&mut self.applied, &mut self.next_sprites);
    }
}
