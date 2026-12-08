# Sourced by `just test` and `just test coverage` (just/test.just): make sure
# the compose Postgres and MinIO in this directory are up, and export the
# SCARAB_TEST_* variables that point the workspace suite at them.
# Run from the repository root.
# shellcheck shell=bash

# Reuse whatever already serves 55432 (an earlier run's container, or an
# ad-hoc dev one); otherwise bring up just the compose Postgres.
if (exec 3<>/dev/tcp/127.0.0.1/55432) 2>/dev/null; then
  echo "==> reusing the Postgres already listening on 127.0.0.1:55432"
else
  docker compose -f deploy/test-services/compose.yaml up -d --wait postgres
fi
export SCARAB_TEST_DATABASE_URL=postgres://scarab:scarab@127.0.0.1:55432/scarab
# The live-S3 test (crates/scarab-storage-s3/tests/minio.rs) wants the
# compose MinIO too — same reuse-or-start dance as Postgres above.
if (exec 3<>/dev/tcp/127.0.0.1/9000) 2>/dev/null; then
  # An earlier run already ran createbuckets; a foreign MinIO with
  # different credentials would wedge it, so do not re-run it here. (A
  # MinIO from before the scarab-test bucket existed needs one manual
  # `docker compose -f deploy/test-services/compose.yaml run --rm createbuckets`.)
  echo "==> reusing the MinIO already listening on 127.0.0.1:9000"
else
  docker compose -f deploy/test-services/compose.yaml up -d --wait minio
  docker compose -f deploy/test-services/compose.yaml run --rm createbuckets
fi
export SCARAB_TEST_S3_ENDPOINT=http://127.0.0.1:9000
# scarab-test: the suite's own bucket (A11), so a suite prune or fixture
# collision cannot eat another stack's state.
export SCARAB_TEST_S3_BUCKET=scarab-test
export SCARAB_TEST_S3_ACCESS_KEY=scarab
export SCARAB_TEST_S3_SECRET_KEY=scarabsecret

# Drop test databases earlier runs left behind (a panicking test skips its
# cleanup, and a fixture Drop that blocks stalls every DROP DATABASE for 60 s,
# so the suite does not drop on Drop). Names are scarab_<kind>_test_<pid>_<n>,
# <pid> being the test process on this host. Only a database whose <pid> no
# longer exists is dropped, so a concurrent run in another worktree is safe, and
# nothing without the scarab_*test_<digits>_<digits> shape is ever touched.
for db in $(docker compose -f deploy/test-services/compose.yaml exec -T postgres \
  psql -U scarab -d scarab -Atc "select datname from pg_database where datname ~ '^scarab_([a-z]+_)?test_[0-9]+_[0-9]+\$'" 2>/dev/null); do
  pid=${db#*test_}
  pid=${pid%%_*}
  # Dead only when the kernel says so (ESRCH). A live pid of another user
  # answers EPERM, and its database must stay.
  if LC_ALL=C kill -0 "$pid" 2>&1 | LC_ALL=C grep -qi 'no such process'; then
    docker compose -f deploy/test-services/compose.yaml exec -T postgres \
      psql -U scarab -d scarab -qc "drop database if exists \"$db\" with (force)" >/dev/null 2>&1 || true
  fi
done
