//! Position filters for freehand strokes. Pressure and other pen inputs stay with each sample.

use std::collections::VecDeque;

use lantern_vector_geom::{Point, Vec2};

pub const DEFAULT_LENGTH: u32 = 12;
pub const MAX_LENGTH: u32 = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    Rope,
    Window,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Rope, Self::Window];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Rope => "rope",
            Self::Window => "window",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.id() == id)
    }
}

#[derive(Default)]
pub(crate) enum Stabilizer {
    #[default]
    Off,
    Rope {
        length: f64,
        tip: Point,
    },
    Window {
        samples: usize,
        points: VecDeque<Point>,
        sum: Vec2,
    },
}

impl Stabilizer {
    pub(crate) fn start(mode: Mode, start: Point, length: u32, zoom: f64) -> Self {
        let length = length.clamp(1, MAX_LENGTH);
        match mode {
            Mode::Off => Self::Off,
            Mode::Rope => Self::Rope { length: f64::from(length) / zoom.max(1e-9), tip: start },
            Mode::Window => Self::Window { samples: length as usize, points: VecDeque::from([start]), sum: start.to_vec2() },
        }
    }

    pub(crate) fn is_on(&self) -> bool {
        !matches!(self, Self::Off)
    }

    pub(crate) fn sample(&mut self, point: Point) -> Point {
        match self {
            Self::Off => point,
            Self::Rope { length, tip } => {
                let delta = point - *tip;
                let distance = delta.hypot();
                if distance > *length {
                    *tip = point - delta * (*length / distance);
                }
                *tip
            }
            Self::Window { samples, points, sum } => {
                if points.len() == *samples
                    && let Some(oldest) = points.pop_front()
                {
                    *sum -= oldest.to_vec2();
                }
                points.push_back(point);
                *sum += point.to_vec2();
                (*sum / points.len() as f64).to_point()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rope_waits_within_its_length_and_follows_beyond_it() {
        let mut rope = Stabilizer::start(Mode::Rope, Point::ZERO, 10, 2.0);
        assert_eq!(rope.sample(Point::new(3.0, 4.0)), Point::ZERO);
        assert_eq!(rope.sample(Point::new(6.0, 8.0)), Point::new(3.0, 4.0));
        assert_eq!(rope.sample(Point::new(2.0, 3.0)), Point::new(3.0, 4.0));
        assert_eq!(rope.sample(Point::new(3.0, 14.0)), Point::new(3.0, 9.0));
    }

    #[test]
    fn moving_average_discards_the_oldest_point_and_converges() {
        let mut window = Stabilizer::start(Mode::Window, Point::ZERO, 3, 1.0);
        let target = Point::new(12.0, 6.0);
        assert_eq!(window.sample(target), Point::new(6.0, 3.0));
        assert_eq!(window.sample(target), Point::new(8.0, 4.0));
        assert_eq!(window.sample(target), target);
        assert_eq!(window.sample(Point::ZERO), Point::new(8.0, 4.0));
    }
}
