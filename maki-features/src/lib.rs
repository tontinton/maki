//! No code, only dependencies with their features. Cargo turns on what the crates named with
//! `-p` ask for. So `-p maki-ui` and `-p maki-server` would each compile the hundred crates
//! below them anew, our own included, over a feature or two. As a dev-dependency of the big
//! crates this one makes their tests and checks ask for the same. It is in no release.
