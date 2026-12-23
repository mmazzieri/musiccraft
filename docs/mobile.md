# The phone app

The phone app for Android and iOS is a project of its own, [WrenMatch](https://github.com/mmazzieri/WrenMatch): it was started here and moved there with its history in December 2026. What it does, how it shares the folder with a computer and how to build it: [its docs/mobile.md](https://github.com/mmazzieri/WrenMatch/blob/main/docs/mobile.md).

A phone is one more computer in [the library folder](library-format.md), and uses the same library code. WrenMatch takes `crates/library` from this repository at one commit of `main`, so a change to the format, the merge, the tags or the queries is made here first, and reaches the phone when WrenMatch moves to a newer commit.
