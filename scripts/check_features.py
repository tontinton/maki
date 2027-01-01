#!/usr/bin/env python3
"""Whether the big crates compile their dependencies alike, alone and with the whole workspace.

`maki-features` is there for that. Where it lacks a feature nothing breaks, but `-p` on that crate
compiles most of the workspace once more.
"""

import re
import subprocess
import sys

CRATES = ["maki", "maki-acp", "maki-lua", "maki-server", "maki-ui"]
TREE = ["cargo", "tree", "--locked", "--target", "x86_64-unknown-linux-gnu"]
SHOW = ["--prefix", "none", "-f", "{p}|{f}"]
# What runs in a build has features of its own. Only without it does a package that is in both
# show what it lacks in the tests.
EDGES = ["no-build,no-proc-macro", "normal,build,dev"]
# `name v1.2.3 (path or kind)|feature,feature`
LINE = re.compile(r"(\S+ v\S+)[^|]*\|(.*)")


def compiled(edges, *selection):
    """Each dependency with its features, once for each set of them that it is compiled with."""
    command = [*TREE, "-e", edges, *SHOW, *selection]
    tree = subprocess.run(command, check=True, stdout=subprocess.PIPE, text=True).stdout
    found = (LINE.match(line.removesuffix(" (*)")) for line in tree.splitlines())
    return {match.groups() for match in found if match}


def main():
    lacking = set()
    for edges in EDGES:
        shared = compiled(edges, "--workspace")
        for crate in CRATES:
            for package, features in compiled(edges, "-p", crate) - shared:
                # Its own `testing` is for the tests of others.
                if package.split()[0] == crate:
                    continue
                wanted = " or ".join(
                    sorted(known for name, known in shared if name == package)
                )
                lacking.add(
                    f"-p {crate}: {package} has [{features}], the workspace [{wanted}]"
                )
    if lacking:
        print("\n".join(sorted(lacking)))
        sys.exit("name the features that are missing in maki-features/Cargo.toml")


if __name__ == "__main__":
    main()
