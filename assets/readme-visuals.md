# README illustrations

The cover, capability atlas, architecture and task-context figures are original
SVG diagrams. They illustrate the current Harness and optional Web workbench;
they are not UI screenshots or measurements of a real model's performance.
Each native Session retains its own AgentLoop. The Web workbench owns the
shared task graph and coordination between persistent child Sessions.

`readme-banner.svg` contains an eight-second motion loop. GitHub uses the
rendered `readme-banner.gif`; `readme-banner-still.png` provides the complete
first frame and the reduced-motion alternative. Other figures remain scalable
static SVGs. The capability atlas has a dedicated two-column mobile layout,
and README figures link to their original size. Fonts use local system
fallbacks; no external font service is used.

To rebuild the cover, use the existing renderer from an adjacent Web checkout,
with its dependencies, Chromium and ffmpeg installed:

```sh
cd /path/to/echidna-web
node docs/readme/render.mjs --chrome /path/to/chrome \
  --source /path/to/echidna-agent/assets/readme-banner.svg
```

These are documentation authoring tools, not Harness or installer dependencies.
Product screenshots and their offline provenance are documented in the
[Web visual sources](https://github.com/F0und-icu/echidna-web/blob/main/docs/readme/README.md).
