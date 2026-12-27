# Exit code 0: fine. 42: a GPU is sick. Anything else: the test is broken.
command -v nvidia-smi || exit 1
found=$(timeout 60 nvidia-smi -L | grep -c "^GPU")
echo "asked for $WANT GPUs, found $found"
[ "$found" -eq "$WANT" ] || exit 42
