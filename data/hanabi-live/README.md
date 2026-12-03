# hanab.live catalogue

`suits.json` is copied unchanged from
[Hanabi-Live/hanabi-live](https://github.com/Hanabi-Live/hanabi-live) at revision
`c0ea16109c9f` (`packages/game/src/json/`). `variants.json` lists every variant's name and
recipe as `https://hanab.live/api/v1/variants` returned them on 2026-12-03 (the server keeps
its variants in its database since that revision, and creates new ones from recipes). They
are licensed under the terms of that repository (GPL-3.0). `src/variants/catalogue.rs` pins
the same revision in `CATALOGUE_REVISION`; update all of them together.
