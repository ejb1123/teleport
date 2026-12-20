//! A Linux tablet shared by the session holding keyboard and mouse control.
//! The compositor maps this absolute device to an output, as for a USB tablet.
use crate::{
    gamepad::{EV_ABS, EV_KEY, RawEvent, SYN, UinputDevice, raw},
    protocol::PenInput,
};
use anyhow::Result;

// linux/input-event-codes.h
const BTN_TOOL_PEN: u16 = 0x140;
const BTN_TOOL_RUBBER: u16 = 0x141;
const BTN_TOUCH: u16 = 0x14a;
const BTN_STYLUS: u16 = 0x14b;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_PRESSURE: u16 = 0x18;
const ABS_TILT_X: u16 = 0x1a;
const ABS_TILT_Y: u16 = 0x1b;
const EXTENT: i32 = 65535;
const PRESSURE: i32 = 4095;

pub struct Tablet {
    // Synthetic test sources must never inject into the developer's desktop.
    device: Option<UinputDevice>,
    tool: Option<u16>,
}

impl Tablet {
    pub fn new(real: bool, width: u32, height: u32) -> Result<Self> {
        // Report a 300 mm long axis, preserving the desktop's aspect ratio.
        // Absolute axes use units/mm, tilt axes use units/radian.
        let resolution = |axis: u32| {
            (f64::from(EXTENT) * f64::from(width.max(height)) / (300.0 * f64::from(axis.max(1))))
                .round() as i32
        };
        let device = if real {
            Some(UinputDevice::create_device(
                "Teleport Pen",
                (0x0001, 0x0001),
                &[BTN_TOOL_PEN, BTN_TOOL_RUBBER, BTN_TOUCH, BTN_STYLUS],
                [
                    (ABS_X, 0, EXTENT, 0, 0, resolution(width)),
                    (ABS_Y, 0, EXTENT, 0, 0, resolution(height)),
                    (ABS_PRESSURE, 0, PRESSURE, 0, 0, 0),
                    (ABS_TILT_X, -90, 90, 0, 0, 57),
                    (ABS_TILT_Y, -90, 90, 0, 0, 57),
                ],
                false,
                true,
            )?)
        } else {
            None
        };
        Ok(Self { device, tool: None })
    }

    fn write(&mut self, events: &[RawEvent]) -> Result<()> {
        if let Some(device) = &mut self.device {
            device.write(events)?;
        } else {
            tracing::info!(?events, "test host pen");
        }
        Ok(())
    }

    pub fn release(&mut self) -> Result<()> {
        if let Some(tool) = self.tool {
            self.write(&[
                raw(EV_KEY, BTN_TOUCH, 0),
                raw(EV_KEY, BTN_STYLUS, 0),
                raw(EV_ABS, ABS_PRESSURE, 0),
                raw(EV_KEY, tool, 0),
                SYN,
            ])?;
            self.tool = None;
        }
        Ok(())
    }

    /// The capture's input boundary has validated all coordinates and ranges.
    pub fn input(&mut self, sample: PenInput) -> Result<()> {
        if !sample.proximity {
            return self.release();
        }
        let tool = if sample.eraser {
            BTN_TOOL_RUBBER
        } else {
            BTN_TOOL_PEN
        };
        // The kernel expects a separate SYN_REPORT when changing tools.
        if self.tool != Some(tool) {
            self.release()?;
        }
        self.write(&report(tool, sample))?;
        self.tool = Some(tool);
        Ok(())
    }

    #[cfg(test)]
    pub fn in_range(&self) -> bool {
        self.tool.is_some()
    }
}

fn report(tool: u16, sample: PenInput) -> [RawEvent; 9] {
    let scale = |value: f64, max: i32| (value * f64::from(max)).round() as i32;
    [
        raw(EV_KEY, BTN_TOUCH, sample.contact.into()),
        raw(EV_KEY, tool, 1),
        raw(EV_KEY, BTN_STYLUS, sample.barrel.into()),
        raw(EV_ABS, ABS_X, scale(sample.x, EXTENT)),
        raw(EV_ABS, ABS_Y, scale(sample.y, EXTENT)),
        raw(EV_ABS, ABS_PRESSURE, scale(sample.pressure, PRESSURE)),
        raw(EV_ABS, ABS_TILT_X, sample.tilt_x.into()),
        raw(EV_ABS, ABS_TILT_Y, sample.tilt_y.into()),
        SYN,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_tilt_and_tool_switches_have_complete_reports() -> Result<()> {
        let sample = PenInput {
            x: 1.0,
            y: 0.25,
            pressure: 0.5,
            tilt_x: -90,
            tilt_y: 23,
            contact: true,
            proximity: true,
            barrel: true,
            eraser: false,
        };
        let events = report(BTN_TOOL_PEN, sample);
        assert_eq!(events[0], raw(EV_KEY, BTN_TOUCH, 1));
        assert_eq!(events[1], raw(EV_KEY, BTN_TOOL_PEN, 1));
        assert_eq!(events[2], raw(EV_KEY, BTN_STYLUS, 1));
        assert_eq!(events[3], raw(EV_ABS, ABS_X, 65535));
        assert_eq!(events[4], raw(EV_ABS, ABS_Y, 16384));
        assert_eq!(events[5], raw(EV_ABS, ABS_PRESSURE, 2048));
        assert_eq!(events[6], raw(EV_ABS, ABS_TILT_X, -90));
        assert_eq!(events[7], raw(EV_ABS, ABS_TILT_Y, 23));
        assert_eq!(events[8], SYN);
        let mut tablet = Tablet::new(false, 1280, 720)?;
        tablet.input(sample)?;
        assert_eq!(tablet.tool, Some(BTN_TOOL_PEN));
        tablet.input(PenInput {
            eraser: true,
            ..sample
        })?;
        assert_eq!(tablet.tool, Some(BTN_TOOL_RUBBER));
        tablet.input(PenInput::default())?;
        assert!(!tablet.in_range());
        Ok(())
    }
}
