# Device features compared with pymobiledevice3

- **Baseline:** `pymobiledevice3` 11.84.0, released on PyPI on 2026-12-25.
- **Our side:** `idevice` 0.1.69 (the inventory also covers 0.1.68, which `xdev` pinned before),
  `xdev-device`, and what `xdev` itself uses.

A client in `idevice` does not count as support. A feature counts only when a command does the
whole job. "Tested offline" means against simulated services. Only a run on a real iPhone or iPad
counts as "verified on a device".
