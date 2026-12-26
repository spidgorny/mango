# Mango Browser v0.1.36 — Raspberry Pi Zero 1 (ARMv6 + QuickJS) Binaries

Prebuilt stripped `arm-unknown-linux-gnueabihf` (ARMv6KZ + VFPv2, glibc 2.27+) binaries from branch `rpi-zero-armv6-quickjs`.

## Download & run on Raspberry Pi Zero 1

```bash
curl -fsSL https://github.com/spidgorny/mango/raw/rpi-zero-binaries/mango-armv6.xz | xz -d > mango
chmod +x mango
./mango --version

# Optional headless screenshot / DOM probe CLI:
curl -fsSL https://github.com/spidgorny/mango/raw/rpi-zero-binaries/headless-armv6.xz | xz -d > headless
chmod +x headless
```
