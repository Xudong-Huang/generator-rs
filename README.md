[![Build Status](https://github.com/Xudong-Huang/generator-rs/workflows/CI/badge.svg)](https://github.com/Xudong-Huang/generator-rs/actions?query=workflow%3ACI)
[![Current Crates.io Version](https://img.shields.io/crates/v/generator.svg)](https://crates.io/crates/generator)
[![Document](https://img.shields.io/badge/doc-generator-green.svg)](https://docs.rs/generator)


# Generator-rs

rust stackful generator library

```toml
[dependencies]
generator = "0.8"
```


## Usage
```rust
use generator::{done, Gn};

fn main() {
    let g = Gn::new_scoped(|mut s| {
        let (mut a, mut b) = (0, 1);
        while b < 200 {
            std::mem::swap(&mut a, &mut b);
            b = a + b;
            s.yield_(b);
        }
        done!();
    });

    for i in g {
        println!("{}", i);
    }
}
```

## Output
```
1
2
3
5
8
13
21
34
55
89
144
233
```

## Goals

- [x] basic send/yield with message support
- [x] generator cancel support
- [x] yield_from support
- [x] panic inside generator support
- [x] stack size tune support
- [x] scoped static type support
- [x] basic coroutine interface support
- [x] stable rust support


##  based on this basic library
- we can easily port python library based on generator into rust
- coroutine framework running on multi thread


## Notices

* This crate supports the platforms below; contributions for other architectures and platforms are welcome!

  | Architecture | Linux | Windows | macOS | Android | OpenBSD | Fuchsia | Other |
  | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
  | **x86_64** | ✅ | ✅ | ✅ | ✅ | ⚠️ | 🔨 | illumos ⚠️, Solaris ⚠️, GNU/Hurd ⚠️ |
  | **aarch64** | ✅ | ✅ | ✅ | ✅ | ⚠️ | 🔨 | iOS ⚠️, tvOS ⚠️, watchOS ⚠️ |
  | **i686** | ✅ | ✅ | — | — | ⚠️ | — | — |
  | **armv7** | ✅ | — | — | — | — | — | — |
  | **loongarch64** | ✅ | — | — | — | — | — | — |
  | **riscv64** | ✅ | — | — | — | — | — | — |
  | **powerpc** | ✅ | — | — | — | — | — | — |
  | **powerpc64** | ✅ | — | — | — | — | — | — |
  | **powerpc64le** | ✅ | — | — | — | — | — | — |
  | **s390x** | ✅ | — | — | — | — | — | — |

  <sub>✅ Tested in CI · 🔨 Build only (CI) · ⚠️ No CI</sub>

## License

This project is licensed under either of the following, at your option:

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
 * MIT License ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)
