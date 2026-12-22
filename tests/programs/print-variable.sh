#!/bin/sh
# Takes the place of the decode process in a test. It writes one variable and gives no report.
printf '%s\n' "${COVERS_TEST_PARENT_ENV-absent}" >&2
exit 1
