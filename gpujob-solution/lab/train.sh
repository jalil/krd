# A pretend training: counts to 10 and saves after every 2 steps.
DIR=${CHECKPOINT_DIR:-/tmp/checkpoints}
mkdir -p "$DIR"
step=$(cat "$DIR/step" 2>/dev/null || echo 0)
echo "starting at step $step"
while [ "$step" -lt 10 ]; do
  sleep 0.5 # here a real program would learn something
  step=$((step + 1))
  echo "step $step"
  if [ $((step % 2)) -eq 0 ]; then
    echo "$step" > "$DIR/step.new"   # write next to the old one
    mv "$DIR/step.new" "$DIR/step"   # then swap in one move
  fi
done
echo "done"
