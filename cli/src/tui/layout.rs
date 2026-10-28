use ratatui::layout::Rect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Auto,
    Bottom,
    Right,
}

#[derive(Clone, Debug)]
pub struct Split {
    pub percent: f64,
    pub placement: Placement,
    pub at_bottom: bool,
    pub focused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Panes {
    pub primary: Rect,
    pub separator: Rect,
    pub secondary: Rect,
}

impl Split {
    pub fn new(percent: f64, placement: Placement) -> Self {
        Self {
            percent: percent.clamp(10.0, 95.0),
            placement,
            at_bottom: placement == Placement::Bottom,
            focused: false,
        }
    }

    pub fn layout(&mut self, screen: Rect, area: Rect) -> Panes {
        if self.placement == Placement::Auto {
            self.at_bottom = screen.height >= screen.width / 2;
        }
        let size = if self.at_bottom {
            area.height
        } else {
            area.width
        };
        let thickness = u16::from(size > 1);
        let available = size.saturating_sub(thickness);
        let primary_size = (f64::from(available) * (100.0 - self.percent) / 100.0) as u16;
        let secondary_size = available - primary_size;
        if self.at_bottom {
            Panes {
                primary: Rect {
                    height: primary_size,
                    ..area
                },
                separator: Rect {
                    y: area.y + primary_size,
                    height: thickness,
                    ..area
                },
                secondary: Rect {
                    y: area.y + primary_size + thickness,
                    height: secondary_size,
                    ..area
                },
            }
        } else {
            Panes {
                primary: Rect {
                    width: primary_size,
                    ..area
                },
                separator: Rect {
                    x: area.x + primary_size,
                    width: thickness,
                    ..area
                },
                secondary: Rect {
                    x: area.x + primary_size + thickness,
                    width: secondary_size,
                    ..area
                },
            }
        }
    }

    pub fn toggle_position(&mut self) {
        self.at_bottom = !self.at_bottom;
        self.placement = if self.at_bottom {
            Placement::Bottom
        } else {
            Placement::Right
        };
    }

    pub fn resize(&mut self, delta: f64) {
        self.percent = (self.percent + delta).clamp(10.0, 95.0);
    }

    pub fn drag_to(&mut self, area: Rect, x: u16, y: u16) {
        let (end, cursor, size) = if self.at_bottom {
            (area.bottom(), y, area.height)
        } else {
            (area.right(), x, area.width)
        };
        if size > 0 {
            self.percent =
                (f64::from(end.saturating_sub(cursor)) * 100.0 / f64::from(size)).clamp(10.0, 95.0);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibleItem {
    pub index: usize,
    pub area: Rect,
    pub line_offset: usize,
}

#[derive(Clone, Debug, Default)]
pub struct List {
    pub start_line: usize,
    pub visible: Vec<VisibleItem>,
}

impl List {
    pub fn layout(
        &mut self,
        area: Rect,
        heights: &[usize],
        cursor: Option<usize>,
    ) -> &[VisibleItem] {
        let height = usize::from(area.height);
        let total: usize = heights.iter().sum();
        self.start_line = self.start_line.min(total.saturating_sub(height));
        if let Some(cursor) = cursor.filter(|&cursor| cursor < heights.len() && height > 0) {
            let start: usize = heights[..cursor].iter().sum();
            let end = start + heights[cursor];
            if start < self.start_line {
                self.start_line = start;
            } else if end > self.start_line + height {
                self.start_line = end.saturating_sub(height);
            }
        }
        self.visible.clear();
        if height == 0 || area.width == 0 {
            return &self.visible;
        }
        let mut position = 0;
        for (index, &item_height) in heights.iter().enumerate() {
            let end = position + item_height;
            let overlap_start = position.max(self.start_line);
            let overlap_end = end.min(self.start_line + height);
            if overlap_start < overlap_end {
                self.visible.push(VisibleItem {
                    index,
                    area: Rect {
                        y: area.y + (overlap_start - self.start_line) as u16,
                        height: (overlap_end - overlap_start) as u16,
                        ..area
                    },
                    line_offset: overlap_start - position,
                });
            }
            position = end;
        }
        &self.visible
    }

    pub fn scroll(&mut self, delta: isize) {
        self.start_line = self.start_line.saturating_add_signed(delta);
    }

    #[cfg(test)]
    pub fn item_at(&self, x: u16, y: u16) -> Option<usize> {
        self.visible
            .iter()
            .find(|item| item.area.contains((x, y).into()))
            .map(|item| item.index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footer {
    pub content: Rect,
    pub input: Rect,
    pub status: Rect,
}

impl Footer {
    pub fn layout(area: Rect, editing: bool) -> Self {
        let footer_height = area.height.min(if editing { 2 } else { 1 });
        let content = Rect {
            height: area.height - footer_height,
            ..area
        };
        let footer = Rect {
            y: content.bottom(),
            height: footer_height,
            ..area
        };
        if !editing {
            return Self {
                content,
                input: Rect::default(),
                status: footer,
            };
        }
        Self {
            content,
            input: Rect {
                height: footer_height.min(1),
                ..footer
            },
            status: Rect {
                y: footer.y + footer_height.min(1),
                height: footer_height.saturating_sub(1),
                ..footer
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_placement_uses_the_whole_screen_and_manual_placement_survives_resizes() {
        let mut split = Split::new(50.0, Placement::Auto);
        let screen = Rect::new(0, 0, 100, 30);
        let panes = split.layout(screen, Rect::new(0, 1, 100, 28));
        assert_eq!(panes.primary, Rect::new(0, 1, 49, 28));
        assert_eq!(panes.separator, Rect::new(49, 1, 1, 28));
        assert_eq!(panes.secondary, Rect::new(50, 1, 50, 28));
        split.toggle_position();
        let panes = split.layout(screen, Rect::new(0, 1, 100, 28));
        assert_eq!(panes.primary, Rect::new(0, 1, 100, 13));
        assert_eq!(panes.secondary, Rect::new(0, 15, 100, 14));
        split.drag_to(Rect::new(0, 1, 100, 28), 0, 0);
        assert_eq!(split.percent, 95.0);
        split.resize(-200.0);
        assert_eq!(split.percent, 10.0);
    }

    #[test]
    fn narrow_screens_do_not_reserve_a_separator_or_overflow() {
        let mut split = Split::new(50.0, Placement::Right);
        for width in 0..=1 {
            let screen = Rect::new(5, 3, width, 1);
            let panes = split.layout(screen, screen);
            assert_eq!(panes.separator.width, 0);
            assert_eq!(panes.secondary.right(), screen.right());
        }
        let footer = Footer::layout(Rect::new(0, 0, 1, 1), true);
        assert_eq!(footer.input.height, 1);
        assert_eq!(footer.status.height, 0);
        assert_eq!(footer.content.height, 0);
    }

    #[test]
    fn variable_height_rows_clip_and_mouse_hits_follow_screen_coordinates() {
        let mut list = List::default();
        list.scroll(3);
        let area = Rect::new(5, 2, 20, 4);
        list.layout(area, &[2, 4, 3], None);
        assert_eq!(
            list.visible,
            vec![
                VisibleItem {
                    index: 1,
                    area: Rect::new(5, 2, 20, 3),
                    line_offset: 1
                },
                VisibleItem {
                    index: 2,
                    area: Rect::new(5, 5, 20, 1),
                    line_offset: 0
                },
            ]
        );
        assert_eq!(list.item_at(5, 4), Some(1));
        assert_eq!(list.item_at(24, 5), Some(2));
        assert_eq!(list.item_at(25, 5), None);
        list.layout(area, &[2, 4, 3], Some(0));
        assert_eq!(list.start_line, 0);
        list.layout(area, &[2, 4, 3], Some(2));
        assert_eq!(list.start_line, 5);
    }

    #[test]
    fn shrinking_content_and_empty_lists_clear_stale_hitboxes() {
        let mut list = List::default();
        let area = Rect::new(0, 0, 20, 3);
        list.layout(area, &[1, 1, 1, 1, 1], Some(4));
        assert_eq!(list.start_line, 2);
        list.layout(area, &[1], None);
        assert_eq!(list.start_line, 0);
        list.layout(area, &[], None);
        assert!(list.visible.is_empty());
    }
}
