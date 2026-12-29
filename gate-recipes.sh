# The recipes the hardware gate covers, which gate-pass.sh builds and gate-verify.sh
# checks. Cheapest first, so a failure surfaces before the expensive compiles. Sourced by
# both, from the boot2deb root.
#
# The image size is the recipe's own for these.
gate_recipes=(
    asus-c201/forky    # Debian's kernel, nothing compiled
    h96-max-m9/forky   # warm tree
    turing-rk1/forky   # compiled kernel + u-boot
)
# The fitted size is an override, not a recipe value. The shipped recipe keeps its
# hand-picked 2G, and this build measures what it would actually have needed.
gate_fitted_recipes=(
    asus-c201-libreboot/mainline-forky   # compiled kernel + fit-sized image
)

b2d() { cargo run -q -p boot2deb-cli -- "$@"; }
