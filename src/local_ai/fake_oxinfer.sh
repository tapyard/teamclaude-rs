#!/bin/sh
# A stand-in for the oxinfer executable (test-helpers/fake-oxinfer.js). A test links it into a directory of its own
# as `oxinfer` and writes `test-binary` beside it. It records its argument list and its environment as it was given
# them, then becomes that test binary running the server of src/local_ai/tests.rs, or the test named in `test-name`.
# It is committed rather than written by the test, so that no file is executed while another thread still holds it
# open for writing.
dir=$(dirname "$0")
# The list appears last and whole: a test takes it for the sign of the launch.
cat "/proc/$$/environ" > "$dir/launch-$$.env"
printf '%s\0' "$@" > "$dir/launch-$$.partial"
mv "$dir/launch-$$.partial" "$dir/launch-$$.argv"
if [ -e "$dir/stubborn" ]; then trap '' TERM; fi
name=$(cat "$dir/test-name" 2>/dev/null || echo local_ai::tests::fake_oxinfer_process)
FAKE_OXINFER_DIR="$dir" exec "$(cat "$dir/test-binary")" "$name" --exact --nocapture --test-threads=1
