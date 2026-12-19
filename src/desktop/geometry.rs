use super::{DesktopError, MonitorInfo, NormPoint, NormRect, Rect};

/// Logical coordinates are local to one monitor. Dividing global offsets by a
/// monitor's scale would move the origin at every mixed-DPI boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalPoint {
    pub monitor_id: String,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone)]
pub struct CoordinateMapper {
    monitors: Vec<MonitorInfo>,
    desktop: Rect,
}

impl Rect {
    fn validate(self) -> Result<(), DesktopError> {
        if self.width == 0
            || self.height == 0
            || self.x.checked_add_unsigned(self.width - 1).is_none()
            || self.y.checked_add_unsigned(self.height - 1).is_none()
        {
            return Err(DesktopError::InvalidInput(format!("bounds {self:?}")));
        }
        Ok(())
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x.abs_diff(self.x) < self.width
            && y.abs_diff(self.y) < self.height
    }
}

impl NormRect {
    pub fn validate(self) -> Result<(), DesktopError> {
        let values = [self.x, self.y, self.width, self.height];
        if values.iter().any(|value| !value.is_finite())
            || self.x < 0.0
            || self.y < 0.0
            || self.x >= 1.0
            || self.y >= 1.0
            || self.width <= 0.0
            || self.height <= 0.0
            || self.x + self.width > 1.0 + 1e-9
            || self.y + self.height > 1.0 + 1e-9
        {
            return Err(DesktopError::InvalidInput(format!("region {self:?}")));
        }
        Ok(())
    }

    /// Validate a caller/model supplied normalized rectangle, clamping minor
    /// right/bottom edge overshoot while rejecting pixel-scale extents.
    pub fn normalized(self) -> Result<Self, DesktopError> {
        let values = [self.x, self.y, self.width, self.height];
        if values.iter().any(|value| !value.is_finite())
            || self.x < 0.0
            || self.y < 0.0
            || self.x >= 1.0
            || self.y >= 1.0
            || self.width <= 0.0
            || self.height <= 0.0
            || self.width > 1.0
            || self.height > 1.0
        {
            return Err(DesktopError::InvalidInput(format!(
                "region {self:?} must use fractions [0,1]"
            )));
        }
        let normalized = Self {
            width: self.width.min(1.0 - self.x),
            height: self.height.min(1.0 - self.y),
            ..self
        };
        normalized.validate()?;
        Ok(normalized)
    }

    /// Crop bounds inside a validated source rectangle. Fractions are measured
    /// from the rectangle's top-left, with the right and bottom edges rounded
    /// outward so thin regions keep at least one pixel.
    pub fn to_rect(self, bounds: Rect) -> Result<Rect, DesktopError> {
        self.validate()?;
        bounds.validate()?;
        let edge = |value: f64, outward: bool| {
            let rounded = value.round();
            if (value - rounded).abs() <= 1e-9 {
                rounded
            } else if outward {
                value.ceil()
            } else {
                value.floor()
            }
        };
        let left = edge(self.x * f64::from(bounds.width), false)
            .clamp(0.0, f64::from(bounds.width - 1)) as u32;
        let top = edge(self.y * f64::from(bounds.height), false)
            .clamp(0.0, f64::from(bounds.height - 1)) as u32;
        let right = edge((self.x + self.width) * f64::from(bounds.width), true)
            .clamp(f64::from(left + 1), f64::from(bounds.width)) as u32;
        let bottom = edge((self.y + self.height) * f64::from(bounds.height), true)
            .clamp(f64::from(top + 1), f64::from(bounds.height)) as u32;
        let x = bounds
            .x
            .checked_add_unsigned(left)
            .ok_or_else(|| DesktopError::InvalidInput(format!("region {:?}", self)))?;
        let y = bounds
            .y
            .checked_add_unsigned(top)
            .ok_or_else(|| DesktopError::InvalidInput(format!("region {:?}", self)))?;
        Ok(Rect {
            x,
            y,
            width: right - left,
            height: bottom - top,
        })
    }
}

impl NormPoint {
    /// Map to integer pixel centers on the original capture, endpoints inclusive.
    pub fn to_pixel(self, bounds: Rect) -> Result<(i32, i32), DesktopError> {
        bounds.validate()?;
        if !(0.0..=1.0).contains(&self.x) || !(0.0..=1.0).contains(&self.y) {
            return Err(DesktopError::InvalidInput(format!("point {self:?}")));
        }
        let axis = |v: f64, start: i32, size: u32| {
            (f64::from(start) + (v * f64::from(size - 1)).round()) as i32
        };
        Ok((
            axis(self.x, bounds.x, bounds.width),
            axis(self.y, bounds.y, bounds.height),
        ))
    }

    pub fn from_pixel(bounds: Rect, x: i32, y: i32) -> Result<Self, DesktopError> {
        bounds.validate()?;
        if !bounds.contains(x, y) {
            return Err(DesktopError::InvalidInput(format!("pixel ({x}, {y})")));
        }
        Ok(Self {
            x: f64::from(x.abs_diff(bounds.x)) / f64::from((bounds.width - 1).max(1)),
            y: f64::from(y.abs_diff(bounds.y)) / f64::from((bounds.height - 1).max(1)),
        })
    }
}

impl CoordinateMapper {
    pub fn new(monitors: Vec<MonitorInfo>) -> Result<Self, DesktopError> {
        let first = monitors
            .first()
            .ok_or_else(|| DesktopError::Unavailable("monitors".into()))?;
        let mut x = first.bounds.x;
        let mut y = first.bounds.y;
        let mut right = x;
        let mut bottom = y;
        for (i, monitor) in monitors.iter().enumerate() {
            let b = monitor.bounds;
            b.validate()?;
            if !monitor.scale_factor.is_finite()
                || monitor.scale_factor <= 0.0
                || monitors[..i].iter().any(|other| other.id == monitor.id)
            {
                return Err(DesktopError::InvalidInput(format!("monitor {monitor:?}")));
            }
            x = x.min(b.x);
            y = y.min(b.y);
            right = right.max(b.x.checked_add_unsigned(b.width - 1).unwrap());
            bottom = bottom.max(b.y.checked_add_unsigned(b.height - 1).unwrap());
        }
        let span = |a: i32, b: i32| {
            a.abs_diff(b)
                .checked_add(1)
                .ok_or_else(|| DesktopError::InvalidInput("desktop extent".into()))
        };
        Ok(Self {
            monitors,
            desktop: Rect {
                x,
                y,
                width: span(x, right)?,
                height: span(y, bottom)?,
            },
        })
    }

    fn monitor(&self, id: &str) -> Result<&MonitorInfo, DesktopError> {
        self.monitors
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| DesktopError::InvalidInput(format!("monitor {id}")))
    }

    pub fn bounds(&self, monitor_id: Option<&str>) -> Result<Rect, DesktopError> {
        match monitor_id {
            Some(id) => Ok(self.monitor(id)?.bounds),
            None => Ok(self.desktop),
        }
    }

    pub fn to_physical(
        &self,
        monitor_id: Option<&str>,
        point: NormPoint,
    ) -> Result<(i32, i32), DesktopError> {
        point.to_pixel(self.bounds(monitor_id)?)
    }

    pub fn to_normalized(
        &self,
        monitor_id: Option<&str>,
        x: i32,
        y: i32,
    ) -> Result<NormPoint, DesktopError> {
        NormPoint::from_pixel(self.bounds(monitor_id)?, x, y)
    }

    pub fn to_logical(
        &self,
        monitor_id: Option<&str>,
        point: NormPoint,
    ) -> Result<LogicalPoint, DesktopError> {
        let (x, y) = self.to_physical(monitor_id, point)?;
        let monitor = match monitor_id {
            Some(id) => self.monitor(id)?,
            None => self
                .monitors
                .iter()
                .find(|m| m.bounds.contains(x, y))
                .ok_or_else(|| DesktopError::InvalidInput(format!("display gap ({x}, {y})")))?,
        };
        Ok(LogicalPoint {
            monitor_id: monitor.id.clone(),
            x: f64::from(x.abs_diff(monitor.bounds.x)) / monitor.scale_factor,
            y: f64::from(y.abs_diff(monitor.bounds.y)) / monitor.scale_factor,
        })
    }

    pub fn from_logical(
        &self,
        monitor_id: Option<&str>,
        point: &LogicalPoint,
    ) -> Result<NormPoint, DesktopError> {
        let m = self.monitor(&point.monitor_id)?;
        let axis = |v: f64, start: i32, size: u32| {
            let px = (v * m.scale_factor).round();
            if v < 0.0 || !(0.0..f64::from(size)).contains(&px) {
                return Err(DesktopError::InvalidInput(format!(
                    "logical point {point:?}"
                )));
            }
            Ok((f64::from(start) + px) as i32)
        };
        self.to_normalized(
            monitor_id,
            axis(point.x, m.bounds.x, m.bounds.width)?,
            axis(point.y, m.bounds.y, m.bounds.height)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_pixel_axis_is_well_defined() {
        let b = Rect {
            x: -1,
            y: -2,
            width: 1,
            height: 1,
        };
        assert_eq!(NormPoint { x: 1.0, y: 1.0 }.to_pixel(b).unwrap(), (-1, -2));
        assert_eq!(
            NormPoint::from_pixel(b, -1, -2).unwrap(),
            NormPoint { x: 0.0, y: 0.0 }
        );
        assert!(
            NormPoint {
                x: f64::NAN,
                y: 0.5
            }
            .to_pixel(b)
            .is_err()
        );
        assert!(
            NormPoint { x: 0.0, y: 0.5 }
                .to_pixel(Rect { width: 0, ..b })
                .is_err()
        );
    }

    #[test]
    fn normalized_regions_crop_native_bounds_and_reject_invalid_values() {
        let bounds = Rect {
            x: -100,
            y: 20,
            width: 400,
            height: 200,
        };
        let region = NormRect {
            x: 0.25,
            y: 0.25,
            width: 0.5,
            height: 0.5,
        };
        assert_eq!(
            region.to_rect(bounds).unwrap(),
            Rect {
                x: 0,
                y: 70,
                width: 200,
                height: 100
            }
        );
        assert_eq!(
            NormRect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0
            }
            .to_rect(bounds)
            .unwrap(),
            bounds
        );
        let minimal = NormRect {
            x: 0.1,
            y: 0.0,
            width: 0.2,
            height: 0.1,
        };
        assert_eq!(
            minimal
                .to_rect(Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                })
                .unwrap(),
            Rect {
                x: 192,
                y: 0,
                width: 384,
                height: 108
            }
        );
        let normalized = NormRect {
            x: 0.77,
            y: 0.02,
            width: 0.35,
            height: 0.06,
        }
        .normalized()
        .unwrap();
        assert_eq!((normalized.x, normalized.y), (0.77, 0.02));
        assert!((normalized.width - 0.23).abs() < 1e-12, "{normalized:?}");
        assert!((normalized.height - 0.06).abs() < 1e-12, "{normalized:?}");
        for bad in [
            NormRect {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            NormRect {
                x: 0.5,
                y: 0.5,
                width: 400.0,
                height: 300.0,
            },
            NormRect {
                x: 0.8,
                y: 0.0,
                width: 0.5,
                height: 0.5,
            },
            NormRect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.5,
            },
            NormRect {
                x: 0.0,
                y: 0.0,
                width: 0.5,
                height: f64::NAN,
            },
            NormRect {
                x: -0.1,
                y: 0.0,
                width: 0.5,
                height: 0.5,
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
            assert!(bad.to_rect(bounds).is_err(), "{bad:?}");
        }
        for bad in [
            NormRect {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            NormRect {
                x: 0.5,
                y: 0.5,
                width: 400.0,
                height: 300.0,
            },
        ] {
            assert!(bad.normalized().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn virtual_bounds_reject_overflow() {
        let monitor = |x: i32| MonitorInfo {
            id: x.to_string(),
            bounds: Rect {
                x,
                y: 0,
                width: 1,
                height: 1,
            },
            scale_factor: 1.0,
            primary: false,
            work_area: None,
        };
        assert!(CoordinateMapper::new(vec![monitor(i32::MIN), monitor(i32::MAX)]).is_err());
    }
}
