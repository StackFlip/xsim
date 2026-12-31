//! `simctl io <device> enumerate`: the screen, input and sound of a simulator in Apple's form.

use crate::capture::display_uuid;
use crate::device_types::{Screen, screen, select};
use crate::execute::{
    SimctlContext, SimctlOutcome, find_device_runtime, push_fmt, resolve_device_and_session,
};
use crate::store::named_uuid;

pub(crate) fn enumerate(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    // A stopped device has the same ports.
    let (device, _, _, runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(found) => found,
        Err((code, message)) => return SimctlOutcome::err(code, message),
    };
    let identifier = &device.device_type_identifier;
    let runtime = find_device_runtime(&runtimes, &device).and_then(|rt| select(rt, identifier));
    let found = runtime.and_then(|rt| Some((screen(&rt, identifier)?, rt.device_type_name)));
    let Some((screen, name)) = found else {
        return SimctlOutcome::err(1, "The description of the device type is not complete.");
    };
    let centihertz = crate::session::refresh_centihz(&ctx.env_vars, &name);
    SimctlOutcome::ok_text(describe(&device.udid, &screen, centihertz))
}

fn describe(udid: &str, screen: &Screen, centihertz: u32) -> String {
    let Screen {
        width,
        height,
        scale,
        dpi,
    } = screen;
    let mut out = String::new();
    let mut port = |uuid: &str, class: &str, identifier: &str, more: &str| {
        push_fmt(
            &mut out,
            format_args!(
                "Port:\n    UUID: {uuid}\n    Class: {class}\n    Port Identifier: {identifier}\n    Power state: On\n{more}\n"
            ),
        );
    };
    port(
        &display_uuid(udid),
        "Display",
        "com.apple.framebuffer.display",
        &format!(
            "    Display class: 0\n    Default width: {width}\n    Default height: {height}\n    Default pixel format: 'BGRA'\n"
        ),
    );
    port(
        &named_uuid(&["display adapter", udid]),
        "DisplayAdapter",
        "com.apple.framebuffer.server",
        &format!(
            "    Connected Screens:
    (1) LCD:
        Screen ID: 1
        Name: LCD
        Unique ID: PurpleMain
        Seed: 1
        Screen Type: Integrated
        Pixel Size: {{{width}, {height}}}
        Dot Pitch: {dpi}
        Mask URL: (none)
        Preferred UI Scale: {scale}
        Pixel Format: 'BGRA'
        Colorspace: sRGB
        HDR Mode: SDR
        Refresh Rate: {centihertz}
"
        ),
    );
    port(
        &named_uuid(&["hid", udid]),
        "LegacyHID",
        "com.apple.CoreSimulator.HID.LegacyHID",
        "",
    );
    port(
        &named_uuid(&["audio", udid]),
        "Audio",
        "com.apple.CoreSimulator.Audio.HostRoute",
        "    Guest Audio Input -> Default Host Audio Device\n    Guest Audio Output -> Default Host Audio Device\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screen_is_described_in_apples_form() {
        let screen = Screen {
            width: 1170,
            height: 2532,
            scale: 3,
            dpi: 460,
        };
        let text = describe("0BADC0DE-0000-4000-8000-0123456789AB", &screen, 6000);
        assert_eq!(text.matches("Port:\n    UUID: ").count(), 4, "{text}");
        assert!(text.contains("    (1) LCD:\n        Screen ID: 1\n"));
        assert!(text.contains("        Pixel Size: {1170, 2532}\n        Dot Pitch: 460\n"));
        assert!(text.contains("    Default width: 1170\n    Default height: 2532\n"));
        // The screenshot names the same display.
        assert!(text.contains(&display_uuid("0BADC0DE-0000-4000-8000-0123456789AB")));
    }
}
