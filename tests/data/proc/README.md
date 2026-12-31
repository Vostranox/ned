# Child process environments

`env/base.env` is a hand-written example of the environment ned inherits.
In the expected environments, `@VERSION@` stands for the current ned version.
Run `cargo xtask bless env` to rebuild the expected `env/<case>.env` files
from the cases in `crates/ned-proc/tests/golden_env.rs`.
