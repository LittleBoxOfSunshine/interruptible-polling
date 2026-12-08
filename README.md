<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# interruptible-polling

General purpose polling tasks with RAII-driven fast clean exits.

See [docs.rs](https://docs.rs/interruptible_polling) for full details.

## Changes in 0.4.1

Fixes the Tokio `TaskChecker::is_running()` result: it is now `true` while active and
`false` after cancellation, matching the synchronous checker and the documented contract.

## License

This project is licensed under either of

- [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0) ([`LICENSE-APACHE`](LICENSE-APACHE))
- [MIT license](https://opensource.org/licenses/MIT) ([`LICENSE-MIT`](LICENSE-MIT))

at your option.

The [SPDX](https://spdx.dev) license identifier for this project is `MIT OR Apache-2.0`.
