#!/usr/bin/env bash
# Hardware-gate build pass: build every recipe gate-recipes.sh lists.
#
# Each build records its outcome beside its artifacts, and gate-verify.sh reads those
# records. So the pass runs to the end rather than stopping at the first failure: a
# board that fails is a finding, not a reason to lose the others. The exit status is
# non-zero when any of them failed.
set -u
cd "$(dirname "$0")" || exit
. ./gate-recipes.sh

status=0
b2d build --keep-going "${gate_recipes[@]}" || status=1
b2d build --keep-going "${gate_fitted_recipes[@]}" --image-size "fit+20%" || status=1
exit "$status"
