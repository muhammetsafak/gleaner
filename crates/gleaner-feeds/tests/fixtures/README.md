# Feed fixtures

`sample.opml` lists three feeds served from `http://127.0.0.1:18080/feeds/*.xml`, so the whole
pipeline can be tried offline. From the repository root:

```sh
python -m http.server 18080 --bind 127.0.0.1 --directory crates/gleaner-feeds/tests/fixtures
```

then, in another terminal, with `feed_score` routed to a `kind = "fake"` provider in the config:

```sh
gleaner feeds import crates/gleaner-feeds/tests/fixtures/sample.opml
gleaner feeds fetch
gleaner brief --stdout
```

The automated tests do not use this server; they serve the same XML through `wiremock`.

`feeds/` (served to the CLI) holds undated copies of the feeds: `brief` only shows items from the
last seven days, and an undated item counts as fetched now, so the walk-through works on any
day. `dated/` holds the same feeds with publication dates; the tests use those together with a
pinned clock.
