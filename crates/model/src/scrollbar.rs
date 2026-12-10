/// A vertical scrollbar whose track is as tall as the visible area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scrollbar {
    viewport: f32,
    max_offset: f32,
    thumb_length: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thumb {
    pub top: f32,
    pub length: f32,
}

impl Scrollbar {
    /// Returns `None` when the content fits in the visible area.
    pub fn new(viewport: f32, max_offset: f32, min_thumb_length: f32) -> Option<Self> {
        (viewport > 0.0 && max_offset > 0.0).then(|| Self {
            viewport,
            max_offset,
            thumb_length: (viewport * viewport / (viewport + max_offset))
                .max(min_thumb_length.min(viewport / 2.0)),
        })
    }

    pub fn thumb(self, offset: f32) -> Thumb {
        Thumb {
            top: self.travel() * offset.clamp(0.0, self.max_offset) / self.max_offset,
            length: self.thumb_length,
        }
    }

    /// The offset that puts the top of the thumb at `top`.
    pub fn offset_for_thumb_top(self, top: f32) -> f32 {
        (top / self.travel() * self.max_offset).clamp(0.0, self.max_offset)
    }

    /// The offset after pressing the track at `position`: one page toward it.
    pub fn offset_after_track_press(self, offset: f32, position: f32) -> f32 {
        let page = if position < self.thumb(offset).top {
            -self.viewport
        } else {
            self.viewport
        };
        (offset + page).clamp(0.0, self.max_offset)
    }

    fn travel(self) -> f32 {
        self.viewport - self.thumb_length
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_scrollbar_when_the_content_fits() {
        assert_eq!(Scrollbar::new(400.0, 0.0, 20.0), None);
        assert_eq!(Scrollbar::new(0.0, 100.0, 20.0), None);
    }

    #[test]
    fn thumb_shows_the_visible_share_and_position() {
        let bar = Scrollbar::new(400.0, 400.0, 20.0).unwrap();
        assert_eq!(
            bar.thumb(0.0),
            Thumb {
                top: 0.0,
                length: 200.0
            }
        );
        assert_eq!(bar.thumb(200.0).top, 100.0);
        assert_eq!(bar.thumb(400.0).top, 200.0);
        assert_eq!(bar.thumb(500.0).top, 200.0);
    }

    #[test]
    fn thumb_keeps_a_minimum_length_but_can_still_move() {
        let bar = Scrollbar::new(400.0, 40_000.0, 20.0).unwrap();
        assert_eq!(
            bar.thumb(40_000.0),
            Thumb {
                top: 380.0,
                length: 20.0
            }
        );
        let tiny = Scrollbar::new(30.0, 1_000.0, 20.0).unwrap();
        assert_eq!(
            tiny.thumb(1_000.0),
            Thumb {
                top: 15.0,
                length: 15.0
            }
        );
    }

    #[test]
    fn dragging_the_thumb_maps_back_to_the_offset() {
        let bar = Scrollbar::new(400.0, 400.0, 20.0).unwrap();
        assert_eq!(bar.offset_for_thumb_top(100.0), 200.0);
        assert_eq!(bar.offset_for_thumb_top(-50.0), 0.0);
        assert_eq!(bar.offset_for_thumb_top(300.0), 400.0);
    }

    #[test]
    fn pressing_the_track_moves_one_page_toward_the_press() {
        let bar = Scrollbar::new(400.0, 1_200.0, 20.0).unwrap();
        assert_eq!(bar.offset_after_track_press(0.0, 350.0), 400.0);
        assert_eq!(bar.offset_after_track_press(1_000.0, 10.0), 600.0);
        assert_eq!(bar.offset_after_track_press(1_000.0, 399.0), 1_200.0);
        assert_eq!(bar.offset_after_track_press(200.0, 0.0), 0.0);
    }
}
