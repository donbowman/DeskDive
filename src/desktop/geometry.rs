use super::{DesktopError, MonitorInfo, NormPoint, Rect};

/// Axis ratios for an output whose logical size is reported in whole units.
///
/// xdg-output reports integer logical sizes, so the two axis ratios can sit
/// slightly on either side of a fractional scale. Placement uses the smaller
/// ratio to keep native captures from overlapping, while display coordinates
/// keep their own inferred or compositor-reported scale.
#[cfg(any(feature = "wayland", test))]
fn axis_ratios(logical: Rect, native: (u32, u32)) -> Result<(f64, f64), DesktopError> {
    if logical.width == 0 || logical.height == 0 || native.0 == 0 || native.1 == 0 {
        return Err(DesktopError::Backend(
            "invalid logical or native monitor size".into(),
        ));
    }
    let sx = f64::from(native.0) / f64::from(logical.width);
    let sy = f64::from(native.1) / f64::from(logical.height);
    if !sx.is_finite() || !sy.is_finite() || sx <= 0.0 || sy <= 0.0 || (sx - sy).abs() > 0.1 {
        return Err(DesktopError::Backend(format!(
            "inconsistent logical and native geometry (scale {sx:.4} vs {sy:.4})"
        )));
    }
    Ok((sx, sy))
}

/// Lower-bound scale used only to place native captures on a shared pixel grid.
///
/// It deliberately does not drive `MonitorInfo::scale_factor`: using the
/// rounded-down ratio for logical coordinates drifts by a pixel on ordinary
/// fractional layouts.
#[cfg(any(feature = "wayland", test))]
pub(crate) fn placement_scale(logical: Rect, native: (u32, u32)) -> Result<f64, DesktopError> {
    let (sx, sy) = axis_ratios(logical, native)?;
    Ok(sx.min(sy))
}

/// Inferred display scale for compositors that do not report an exact one.
///
/// Averaging the axis ratios matches the logical-size estimate used by the
/// fallback and overlay paths; it is kept separate from `placement_scale`.
#[cfg(any(feature = "wayland", test))]
pub(crate) fn inferred_display_scale(
    logical: Rect,
    native: (u32, u32),
) -> Result<f64, DesktopError> {
    let (sx, sy) = axis_ratios(logical, native)?;
    Ok((sx + sy) * 0.5)
}

/// Validate a compositor-reported or inferred display scale without rewriting it.
#[cfg(any(feature = "wayland", test))]
pub(crate) fn display_scale(
    logical: Rect,
    native: (u32, u32),
    scale: f64,
) -> Result<f64, DesktopError> {
    let (sx, sy) = axis_ratios(logical, native)?;
    if !scale.is_finite() || scale <= 0.0 {
        return Err(DesktopError::Backend(format!(
            "invalid monitor scale {scale}"
        )));
    }
    if (scale - sx).abs() > 0.1 || (scale - sy).abs() > 0.1 {
        return Err(DesktopError::Backend(format!(
            "inconsistent logical and native geometry for scale {scale}"
        )));
    }
    Ok(scale)
}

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
    fn placement_scale_uses_the_lower_axis_ratio() {
        let rect = |width, height| Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        // Rotated 2560x1440 at 1.2: logical height rounds 2133.33 down.
        let rotated = placement_scale(rect(1200, 2133), (1440, 2560)).unwrap();
        assert!((rotated - 1.2).abs() < 1e-12, "{rotated}");
        // Same output unrotated: logical width rounds 2133.33 down.
        let unrotated = placement_scale(rect(2133, 1200), (2560, 1440)).unwrap();
        assert!((unrotated - 1.2).abs() < 1e-12, "{unrotated}");
        let mixed = placement_scale(rect(2457, 1029), (3440, 1440)).unwrap();
        assert!((mixed - 1440.0 / 1029.0).abs() < 1e-12, "{mixed}");
        assert!(placement_scale(rect(1200, 0), (1440, 0)).is_err());
        assert!(placement_scale(rect(1920, 1080), (1920, 1920)).is_err());
    }

    #[test]
    fn inferred_display_scale_matches_fallback_coordinates() {
        let rect = |width, height| Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let rotated = inferred_display_scale(rect(1200, 2133), (1440, 2560)).unwrap();
        assert!((rotated - 1.2000937646507266).abs() < 1e-12, "{rotated}");
        let expected = (3840.0 / 2560.0 + 1600.0 / 1067.0) * 0.5;
        let inferred = inferred_display_scale(rect(2560, 1067), (3840, 1600)).unwrap();
        assert!((inferred - expected).abs() < 1e-12, "{inferred}");
        let info = MonitorInfo {
            id: "main".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 1600,
            },
            scale_factor: inferred,
            primary: true,
            work_area: None,
        };
        assert_eq!(info.logical_bounds().width, 2560);
        let mapper = CoordinateMapper::new(vec![info]).unwrap();
        let point = mapper
            .from_logical(
                None,
                &LogicalPoint {
                    monitor_id: "main".into(),
                    x: 1400.0,
                    y: 0.0,
                },
            )
            .unwrap();
        assert_eq!(mapper.to_physical(None, point).unwrap(), (2100, 0));
        assert!(inferred_display_scale(rect(1200, 0), (1440, 0)).is_err());
    }

    #[test]
    fn display_scale_preserves_reported_fractional_scales() {
        let rect = |width, height| Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        // Mixed-direction rounding: sx > 1.4 > sy. A genuine reported 1.4
        // must survive instead of collapsing to the smaller ratio 1.3994169.
        let mixed = rect(2457, 1029);
        let reported = display_scale(mixed, (3440, 1440), 1.4).unwrap();
        assert!((reported - 1.4).abs() < 1e-12, "{reported}");
        let info = MonitorInfo {
            id: "main".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 3440,
                height: 1440,
            },
            scale_factor: reported,
            primary: true,
            work_area: None,
        };
        assert_eq!(info.logical_bounds().width, 2457);
        // A configured fractional scale below its rounded-down geometry ratios
        // is preserved.
        let configured = display_scale(rect(1371, 771), (1920, 1080), 1.4).unwrap();
        assert!((configured - 1.4).abs() < 1e-12, "{configured}");
        assert!(display_scale(rect(1200, 2133), (1440, 2560), f64::NAN).is_err());
        assert!(display_scale(rect(1200, 2133), (1440, 2560), 1.8).is_err());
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
