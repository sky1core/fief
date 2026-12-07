use crate::working_spinner::{
    Body, Change, RoundedRect, Shade, ShadePaint, SpinnerId, SpinnerLayers, Sprite, Surface,
    Timing, dot_bounds,
};
use gpui::{Bounds, Pixels, Point, Rgba, Window};
use objc2::{rc::Retained, runtime::AnyObject};
use objc2_app_kit::NSView;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBlendMode, CGColor, CGColorSpace,
    CGContext, CGImageAlphaInfo, CGMutablePath,
};
use objc2_foundation::{NSArray, NSNumber, NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::{
    CACurrentMediaTime, CAGradientLayer, CAKeyframeAnimation, CALayer, CAMediaTiming,
    CATransaction, CATransform3D, kCAAnimationDiscrete,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{collections::HashMap, ptr, time::Instant};

pub(super) struct MacSpinnerLayers {
    backing: Retained<CALayer>,
    container: Option<Retained<CALayer>>,
    layers: HashMap<SpinnerId, Spinner>,
    surface: Option<Surface>,
    epoch: Option<f64>,
}

struct Spinner {
    clip: Retained<CALayer>,
    rotor: Rotor,
    shading: Option<Shading>,
    sprite: Option<Sprite>,
    scale: f32,
}

struct Rotor {
    layer: Retained<CALayer>,
    dots: [Retained<CALayer>; 6],
}

struct Shading {
    layer: Retained<CALayer>,
    mask: Rotor,
}

impl MacSpinnerLayers {
    pub(super) fn new(window: &Window) -> Option<Self> {
        let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
        else {
            return None;
        };
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        Some(Self {
            backing: view.layer()?,
            container: None,
            layers: HashMap::new(),
            surface: None,
            epoch: None,
        })
    }
}

impl SpinnerLayers for MacSpinnerLayers {
    fn apply(&mut self, surface: Surface, changes: &[Change]) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        let container = self.container.get_or_insert_with(|| {
            let container = CALayer::new();
            container.setTransform(CATransform3D::new_scale(1., -1., 1.));
            self.backing.addSublayer(&container);
            container
        });
        let old = self.surface.replace(surface);
        if old.is_none_or(|old| old.size != surface.size) {
            let size = NSSize::new(surface.size.width.into(), surface.size.height.into());
            container.setBounds(NSRect::new(NSPoint::ZERO, size));
            container.setPosition(NSPoint::new(size.width / 2., size.height / 2.));
        }
        let timing_changed = old.is_none_or(|old| old.timing != surface.timing);
        let scale_changed = old.is_none_or(|old| old.scale != surface.scale);
        let epoch = *self.epoch.get_or_insert_with(|| {
            CACurrentMediaTime()
                - Instant::now()
                    .duration_since(surface.timing.epoch)
                    .as_secs_f64()
        });
        let animation_key = NSString::from_str("transform.rotation.z");
        let mut animation = None;
        let mut animate = |layer: &CALayer| {
            let animation =
                animation.get_or_insert_with(|| rotation(surface.timing, epoch, &animation_key));
            layer.addAnimation_forKey(animation, Some(&animation_key));
        };
        for change in changes {
            if let Some(sprite) = &change.sprite {
                let spinner = self
                    .layers
                    .entry(change.id)
                    .or_insert_with(|| Spinner::new(container, surface.scale));
                let was_visible = spinner.sprite.as_ref().is_some_and(|old| old.visible);
                let had_shade = spinner.shading.is_some();
                spinner.update(sprite, surface.scale, &animation_key);
                if sprite.visible && !timing_changed {
                    if !was_visible {
                        spinner.for_each_rotor(&mut animate);
                    } else if !had_shade && let Some(shading) = &spinner.shading {
                        animate(&shading.mask.layer);
                    }
                }
            } else if let Some(layer) = self.layers.remove(&change.id) {
                layer.clip.removeFromSuperlayer();
            }
        }
        if timing_changed || scale_changed {
            for spinner in self.layers.values_mut() {
                spinner.set_scale(surface.scale);
                if timing_changed && spinner.sprite.as_ref().is_some_and(|sprite| sprite.visible) {
                    spinner.for_each_rotor(&mut animate);
                }
            }
        }
        if self.layers.is_empty()
            && let Some(container) = self.container.take()
        {
            container.removeFromSuperlayer();
            self.surface = None;
        }
        CATransaction::commit();
    }
}

impl Drop for MacSpinnerLayers {
    fn drop(&mut self) {
        if let Some(container) = &self.container {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            container.removeFromSuperlayer();
            CATransaction::commit();
        }
    }
}

impl Spinner {
    fn new(container: &CALayer, scale: f32) -> Self {
        let clip = CALayer::new();
        let rotor = Rotor::new(scale);
        clip.setMasksToBounds(true);
        clip.addSublayer(&rotor.layer);
        container.addSublayer(&clip);
        Self {
            clip,
            rotor,
            shading: None,
            sprite: None,
            scale,
        }
    }

    fn update(&mut self, sprite: &Sprite, scale: f32, key: &NSString) {
        let old = self.sprite.replace(sprite.clone());
        let old = old.as_ref();
        let clip_changed = old.is_none_or(|old| old.clip != sprite.clip);
        let bounds_changed = old.is_none_or(|old| old.bounds != sprite.bounds);
        if clip_changed {
            self.clip.setFrame(rect(sprite.clip));
        }
        if self.scale != scale {
            self.set_scale(scale);
        } else if clip_changed || old.is_some_and(|old| old.bodies() != sprite.bodies()) {
            self.update_body_mask(sprite);
        }

        if clip_changed || bounds_changed {
            self.rotor.layout(sprite, old);
        }
        if old.is_none_or(|old| old.color != sprite.color) {
            let color_space = CGColorSpace::new_device_rgb().expect("DeviceRGB");
            let rgb = gpui::rgb(sprite.color);
            let rgba = [rgb.r.into(), rgb.g.into(), rgb.b.into(), 1.];
            let color =
                unsafe { CGColor::new(Some(&color_space), rgba.as_ptr()) }.expect("spinner RGB");
            self.rotor.set_color(&color);
        }

        if sprite.shades().is_empty() {
            if let Some(shading) = self.shading.take() {
                shading.layer.removeFromSuperlayer();
            }
        } else {
            let shading = self
                .shading
                .get_or_insert_with(|| Shading::new(&self.clip, scale));
            if clip_changed || bounds_changed || old.is_none_or(|old| old.shades().is_empty()) {
                shading
                    .layer
                    .setFrame(rect(Bounds::new(Point::default(), sprite.clip.size)));
                shading
                    .mask
                    .layout(sprite, old.filter(|old| !old.shades().is_empty()));
            }
            if clip_changed || old.is_none_or(|old| old.shades() != sprite.shades()) {
                shading.update(sprite);
            }
        }

        if old.is_none_or(|old| old.visible != sprite.visible) {
            self.clip.setHidden(!sprite.visible);
            if !sprite.visible {
                self.for_each_rotor(|rotor| rotor.removeAnimationForKey(key));
            }
        }
    }

    fn update_body_mask(&self, sprite: &Sprite) {
        let mask = (!sprite.bodies().is_empty())
            .then(|| body_mask(sprite.clip, sprite.bodies(), self.scale));
        unsafe { self.clip.setMask(mask.as_deref()) };
    }

    fn for_each_rotor(&self, mut f: impl FnMut(&CALayer)) {
        f(&self.rotor.layer);
        if let Some(shading) = &self.shading {
            f(&shading.mask.layer);
        }
    }

    fn set_scale(&mut self, scale: f32) {
        if self.scale == scale {
            return;
        }
        self.scale = scale;
        self.rotor.set_scale(scale);
        if let Some(shading) = &self.shading {
            shading.mask.set_scale(scale);
        }
        if let Some(sprite) = &self.sprite {
            self.update_body_mask(sprite);
        }
    }
}

impl Rotor {
    fn new(scale: f32) -> Self {
        let layer = CALayer::new();
        let dots = std::array::from_fn(|_| {
            let dot = CALayer::new();
            dot.setContentsScale(f64::from(scale));
            layer.addSublayer(&dot);
            dot
        });
        Self { layer, dots }
    }

    fn layout(&self, sprite: &Sprite, old: Option<&Sprite>) {
        let local = sprite.bounds - sprite.clip.origin;
        self.layer.setFrame(rect(local));
        if old.is_none_or(|old| old.bounds.size != sprite.bounds.size) {
            for (trail, dot) in self.dots.iter().enumerate() {
                let bounds = dot_bounds(sprite.bounds.size.width, 0, trail);
                dot.setFrame(rect(bounds));
                dot.setCornerRadius(f64::from(bounds.size.width) / 2.);
            }
        }
    }

    fn set_color(&self, color: &CGColor) {
        for dot in &self.dots {
            dot.setBackgroundColor(Some(color));
        }
    }

    fn set_scale(&self, scale: f32) {
        for dot in &self.dots {
            dot.setContentsScale(f64::from(scale));
        }
    }
}

impl Shading {
    fn new(clip: &CALayer, scale: f32) -> Self {
        let layer = CALayer::new();
        let mask = Rotor::new(scale);
        mask.set_color(&CGColor::new_generic_gray(1., 1.));
        unsafe { layer.setMask(Some(&mask.layer)) };
        clip.addSublayer(&layer);
        Self { layer, mask }
    }

    fn update(&self, sprite: &Sprite) {
        unsafe { self.layer.setSublayers(None) };
        for shade in sprite.shades() {
            let layer = shade_layer(*shade, sprite.clip.origin);
            self.layer.addSublayer(&layer);
        }
    }
}

fn shade_layer(shade: Shade, origin: Point<Pixels>) -> Retained<CALayer> {
    let clip = CALayer::new();
    clip.setFrame(rect(shade.clip - origin));
    clip.setMasksToBounds(true);
    match shade.paint {
        ShadePaint::Gradient { bounds, colors } => {
            let gradient = CAGradientLayer::new();
            gradient.setFrame(rect(bounds - shade.clip.origin));
            let left: Rgba = colors.left.into();
            let right: Rgba = colors.right.into();
            let left =
                CGColor::new_srgb(left.r.into(), left.g.into(), left.b.into(), left.a.into());
            let right = CGColor::new_srgb(
                right.r.into(),
                right.g.into(),
                right.b.into(),
                right.a.into(),
            );
            unsafe {
                gradient.setColors(Some(&NSArray::from_slice(&[left.as_ref(), right.as_ref()])))
            };
            gradient.setStartPoint(NSPoint::new(0., 0.5));
            gradient.setEndPoint(NSPoint::new(1., 0.5));
            clip.addSublayer(&gradient);
        }
        ShadePaint::Shadow {
            shape,
            offset,
            blur_radius,
            color,
        } => {
            let shadow = CALayer::new();
            shadow.setFrame(rect(shape.bounds - shade.clip.origin));
            let path = CGMutablePath::new();
            add_rounded_rect(
                &path,
                Bounds::new(Point::default(), shape.bounds.size),
                shape,
            );
            let color: Rgba = color.into();
            let rgb = CGColor::new_srgb(color.r.into(), color.g.into(), color.b.into(), 1.);
            shadow.setShadowPath(Some(&path));
            shadow.setShadowColor(Some(&rgb));
            shadow.setShadowOpacity(color.a);
            shadow.setShadowOffset(NSSize::new(offset.x.into(), offset.y.into()));
            shadow.setShadowRadius(blur_radius.into());
            clip.addSublayer(&shadow);
        }
    }
    clip
}

fn body_mask(clip: Bounds<Pixels>, bodies: &[Body], scale: f32) -> Retained<CALayer> {
    let bounds = Bounds::new(Point::default(), clip.size);
    let scale = f64::from(scale);
    let width = (f64::from(bounds.size.width) * scale).ceil() as usize;
    let height = (f64::from(bounds.size.height) * scale).ceil() as usize;
    let color_space = CGColorSpace::new_device_rgb().expect("DeviceRGB");
    let context = unsafe {
        CGBitmapContextCreate(
            ptr::null_mut(),
            width,
            height,
            8,
            0,
            Some(&color_space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
    .expect("spinner mask bitmap");
    let context = Some(&*context);
    CGContext::scale_ctm(
        context,
        width as f64 / f64::from(bounds.size.width),
        height as f64 / f64::from(bounds.size.height),
    );
    CGContext::set_rgb_fill_color(context, 1., 1., 1., 1.);
    CGContext::fill_rect(context, rect(bounds));
    CGContext::set_blend_mode(context, CGBlendMode::DestinationOut);
    for &Body {
        shape,
        clip: body_clip,
    } in bodies
    {
        CGContext::save_g_state(context);
        CGContext::clip_to_rect(context, rect(body_clip - clip.origin));
        let path = CGMutablePath::new();
        add_rounded_rect(&path, shape.bounds - clip.origin, shape);
        CGContext::add_path(context, Some(&path));
        CGContext::fill_path(context);
        CGContext::restore_g_state(context);
    }
    let image = CGBitmapContextCreateImage(context).expect("spinner mask image");
    let mask = CALayer::new();
    mask.setFrame(rect(bounds));
    mask.setContentsScale(scale);
    unsafe { mask.setContents(Some(image.as_ref())) };
    mask
}

fn add_rounded_rect(path: &CGMutablePath, bounds: Bounds<Pixels>, shape: RoundedRect) {
    let radii = shape.corners;
    if radii == gpui::Corners::default() {
        unsafe { CGMutablePath::add_rect(Some(path), ptr::null(), rect(bounds)) };
        return;
    }
    let left = f64::from(bounds.left());
    let top = f64::from(bounds.top());
    let right = f64::from(bounds.right());
    let bottom = f64::from(bounds.bottom());
    let middle = (left + right) / 2.;
    unsafe {
        CGMutablePath::move_to_point(Some(path), ptr::null(), middle, top);
        for ((x, y), (next_x, next_y), radius) in [
            ((right, top), (right, bottom), radii.top_right),
            ((right, bottom), (left, bottom), radii.bottom_right),
            ((left, bottom), (left, top), radii.bottom_left),
            ((left, top), (middle, top), radii.top_left),
        ] {
            CGMutablePath::add_arc_to_point(
                Some(path),
                ptr::null(),
                x,
                y,
                next_x,
                next_y,
                radius.into(),
            );
        }
    }
    CGMutablePath::close_subpath(Some(path));
}

fn rect(bounds: Bounds<Pixels>) -> NSRect {
    NSRect::new(
        NSPoint::new(bounds.origin.x.into(), bounds.origin.y.into()),
        NSSize::new(bounds.size.width.into(), bounds.size.height.into()),
    )
}

fn rotation(timing: Timing, epoch: f64, key: &NSString) -> Retained<CAKeyframeAnimation> {
    let animation = CAKeyframeAnimation::animationWithKeyPath(Some(key));
    let steps = timing.steps();
    let key_times: Vec<_> = (0..=steps)
        .map(|step| NSNumber::new_f64(f64::from(step) / f64::from(steps)))
        .collect();
    let values: Vec<Retained<AnyObject>> = (0..steps)
        .map(|step| {
            NSNumber::new_f64(std::f64::consts::TAU * f64::from(step) / f64::from(steps)).into()
        })
        .collect();
    animation.setKeyTimes(Some(&NSArray::from_retained_slice(&key_times)));
    unsafe {
        animation.setValues(Some(&NSArray::from_retained_slice(&values)));
        animation.setCalculationMode(kCAAnimationDiscrete);
    }
    animation.setDuration(Timing::PERIOD.as_secs_f64());
    animation.setBeginTime(epoch);
    animation.setRepeatCount(f32::INFINITY);
    animation.setRemovedOnCompletion(false);
    animation
}
