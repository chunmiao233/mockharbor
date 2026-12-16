# mockharbor

**Turn a JSON file into a realistic REST API in seconds, with no database setup.**

`mockharbor` is a single local Rust binary for front-end development, prototypes, demos, and tests. It serves a JSON file as a REST API and keeps all write operations in memory.

### Features and comparison

- Collection resources with GET, POST, PUT, PATCH, and DELETE, plus read-only singleton objects.
- Integer and string resource IDs, including ID generation and strict type matching.
- Filtering, dot-path filtering, stable sorting, page/limit pagination, offset pagination, `_embed`, and `_expand` for the documented naming conventions.
- Custom route mappings, static files, CORS, request delay, watch-only reloads, and `--read-only`.
- **Compared with json-server:** `mockharbor` targets only the explicitly documented v1 subset and is not a drop-in or fully compatible replacement. Features such as `_like`, comparison operators, custom foreign keys, custom singularization, JavaScript config/plugins, and unlisted behavior are not implemented.

## 中文介绍

mockharbor 是一个单文件 Rust 程序，能把一份 JSON 文件直接变成一套可用的 REST API，几秒钟就能跑起来，不需要装数据库。前端开发、做原型、演示和自动化测试时，可以用它当本地模拟后端：集合资源支持 GET、POST、PUT、PATCH、DELETE，写操作只保存在内存里；支持按字段和点路径过滤、稳定排序、分页、`_embed` / `_expand` 关联展开，还能托管静态文件、开 CORS、加请求延迟、监听文件变化自动重载，或用 `--read-only` 只读运行。它对标的是 json-server，但只实现其明确文档化的 v1 子集，不是完全兼容的替代品——`_like`、比较运算符、自定义外键、JS 插件等不在实现范围内。

## Install

From the repository root:

```bash
cargo install --path . --locked
```

Prebuilt archives for Linux x86_64 GNU and macOS Apple Silicon (aarch64) are published on the GitHub Releases page; each archive contains only the `mockharbor` executable, and checksums for all archives are published in the release's `SHA256SUMS` file. On other platforms, build from source with the command above.

## Quick start

Start the API with the included fixture:

```bash
mockharbor fixtures/db.json
```

It prints a line such as `Listening on http://127.0.0.1:3000`. Then fetch a collection:

```bash
curl -sS http://127.0.0.1:3000/posts
```

Fetch one resource:

```bash
curl -i -sS http://127.0.0.1:3000/posts/1
```

## Safety and persistence

- **Writes are memory-only.** POST, PUT, PATCH, and DELETE change the active snapshot but never rewrite the JSON database file. Restarting `mockharbor` restores the file's original data, and stopping the process discards in-memory writes.
- **The default listener is loopback only** (`127.0.0.1:3000`). There is no authentication, authorization, or TLS. Do not expose `mockharbor` to an untrusted network or bind it to a public interface unless you understand the risk.
- `--read-only` rejects write requests with `405`.
- `--watch` reloads only the database file. Invalid replacements are reported on stderr while the previous valid snapshot remains active.

## CLI

```text
mockharbor [--host <IP>] [--port <PORT>] [--delay <MS>] [--static <DIR>]
           [--routes <FILE>] [--no-cors] [--read-only] [--watch]
           [--help] [--version] <DB|->
```

- `<DB>` is a UTF-8 JSON object file; use `-` to read one complete JSON document from stdin.
- `--host` accepts an IPv4 or IPv6 literal only.
- `--port` accepts `0` through `65535`; `0` asks the operating system for an available port.
- `--delay` adds the specified 0–60000 ms delay to every parsed HTTP request.
- `--static <DIR>` enables static file serving after API routes.
- `--routes <FILE>` loads a JSON route mapping.
- `--no-cors` omits all CORS headers.
- `--watch` checks the database file before each request; it is not available with stdin input.

## Example requests

```bash
curl -sS "http://127.0.0.1:3000/posts?user.id=1&_sort=id&_order=desc&_page=1&_limit=2"

curl -i -sS \
  -H 'Content-Type: application/json' \
  -d '{"title":"new"}' \
  http://127.0.0.1:3000/posts

curl -i -sS -X PATCH \
  -H 'Content-Type: application/json' \
  -d '{"title":"changed"}' \
  http://127.0.0.1:3000/posts/1

curl -i -sS -X DELETE http://127.0.0.1:3000/posts/1
```

All responses are compact UTF-8 JSON without a trailing newline. OPTIONS, HEAD, CORS, static files, request limits, and custom routes follow the v1 specification.
