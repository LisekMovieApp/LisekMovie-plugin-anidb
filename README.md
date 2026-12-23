# LisekMovie-plugin-anidb

aniDB metadata provider extension for [LisekMovie](https://github.com/LisekMovieApp/LisekMovie-app), the self-hosted video-on-demand server.

| | |
|---|---|
| Provider key | `anidb` |
| Covers | Anime |
| Status | Experimental: only by aniDB id, there is no title search |
| API key | Required: a registered client (https://anidb.net/software/add), entered as `client` or `client:version` |
| Fix match ids | `anidb:69`, `https://anidb.net/anime/69`, or `69` with aniDB picked |

## What it does

HTTP API (gzip XML): titles in many languages, synopsis, rating, weighted tags, main picture, episodes with titles, dates and lengths. aniDB has one entry per season; season N is found by following "Sequel" relations and gets the **picture of its own entry**. The HTTP API has no title search: that needs a local index of the daily `anime-titles.xml.gz` dump, which is not written.

Extra data for later (`item_external_metadata`): `relations`, `titles`, `staff`, `characters`, `facts`, all in the same document.

What every plugin can and cannot do: [docs/WTYCZKI_STAN.md](docs/WTYCZKI_STAN.md) (Polish).

## Terms of the source

At most one page every two seconds and heavy local caching; asking for the same data again and again brings a ban ([HTTP API](https://wiki.anidb.net/HTTP_API_Definition)). This plugin waits between requests and keeps answers for 7 days. The API is offered over plain http only.

## How it plugs in

The crate implements `lisek_plugin_api::MetadataProvider` and is compiled into `lisek-server` as a Cargo path dependency; there is no runtime plugin loading. Clone it **next to** `LisekMovie-app`:

```
LisekMovie/
  LisekMovie-app/
  LisekMovie-plugin-anidb/
  ...
```

The server lists the provider under **Admin → Plugins**. Turn it on, add the key if it needs one, test the connection, and set its priority, globally or per library. A plugin that is off makes no requests.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo deny check licenses sources bans
```

Tests run against a local mock server; nothing calls the real service.

## License

[MIT](LICENSE), like LisekMovie itself.
