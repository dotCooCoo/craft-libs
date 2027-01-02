# craft-machine

Shared cutter capabilities, validation, encoding and send sessions for Craft apps. Look up a model in `DeviceRegistry`, prepare a `CutJob` and validate it against the selected capabilities. Encoding a job does not open a device. Sending it requires an explicit transport.

The default build includes dry runs, mock transports and transcript tests. Enable `serial`, `usb` or `bluetooth` for native device access. The browser example in `cutter-check.html` needs WebUSB and Web Bluetooth with `--cfg=web_sys_unstable_apis`.

A dry run or a send returns an error when a setting that is on can't run:

- Weld takes up to 5,000 closed contours in one operation. Open paths do not count. A contour is a hole only when no part of it is outside the contour around it and it does not reach a side of that contour's bounding box. Finding the holes must not take too much work.
- Interior first works for any number of paths, until finding which contours lie inside which takes too much work.
- The overcut has to fit in the cutting area too.
- A laser operation that traces something needs a power value (`force`) when the machine's profile has a force range.

The protocol encoders live in [craft-plotter](../plotter) and [craft-gcode](../gcode). See the [StencilCraft machine notes](https://github.com/storytold/stencilcraft/blob/main/docs/machine.md) for device and media table provenance.
