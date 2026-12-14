# Copyright 2026 The gVisor Authors.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Slice 2: exec and stdio, with and without a terminal (ctr).

start_sleeper() {
	ctr_run -d "$IMAGE" "$1" sleep 100000
	wait_for 10 is_status "$1" RUNNING
}
stop_sleeper() {
	ctr task kill -s KILL "$1" >/dev/null 2>&1 || true
	wait_for 10 is_status "$1" STOPPED
	ctr task delete "$1" >/dev/null 2>&1 || true
	ctr container delete "$1"
}

# ctr run and ctr task exec always forward their stdin (there is no -i).
# ctr run sends CloseIO when its stdin reaches EOF, but only once NewTask
# has returned (cmd/ctr/commands/tasks/tasks_unix.go: stdinC.closer is set
# after container.NewTask). Input that ends while the task is still being
# created never gets a CloseIO, with any shim, so hold stdin open briefly.
t_stdin() {
	assert_eq "$({ sleep 2; echo hello-stdin; } | ctr_run --rm "$IMAGE" io-stdin cat)" hello-stdin stdin
}

t_stdin_eof_closes() {
	# wc only exits when it sees EOF on stdin.
	assert_eq "$({ sleep 2; printf 'a\nb\n'; } | ctr_run --rm "$IMAGE" io-eof wc -l | tr -d ' ')" 2 "line count"
}

t_large_output() {
	local n=$((16 * 1024 * 1024))
	assert_eq "$(ctr_run --rm "$IMAGE" io-big head -c "$n" /dev/zero | wc -c | tr -d ' ')" "$n" "bytes"
}

t_large_stdin() {
	local n=$((8 * 1024 * 1024))
	assert_eq "$(head -c "$n" /dev/zero | ctr_run --rm "$IMAGE" io-bigin wc -c | tr -d ' ')" "$n" "bytes"
}

t_run_tty() {
	# script -e returns ctr's status, so the container's `exit 3` fails the
	# pipeline; capture it instead of letting set -e end the test.
	local o r=0; o="$(with_pty "$CTRD_DIR/ctr -a $SOCK -n $NS run --rm -t --runtime $SHIM_PATH --runtime-config-path $SHIM_CFG $IMAGE io-tty sh -c '[ -t 0 ] && [ -t 1 ] && echo is-a-tty; exit 3'" | tr -d '\r')" || r=$?
	assert_contains "$o" is-a-tty "tty output"
	assert_eq "$r" 3 "tty exit code"
}

t_exec_exit_code_and_output() {
	start_sleeper ex-basic
	assert_eq "$(ctr task exec --exec-id e1 ex-basic sh -c 'echo from-exec')" from-exec output
	assert_eq "$(rc ctr task exec --exec-id e2 ex-basic sh -c 'exit 3')" 3 "exec exit code"
	assert_eq "$(echo piped | ctr task exec --exec-id e3 ex-basic cat)" piped "exec stdin"
	stop_sleeper ex-basic
}

t_exec_tty() {
	start_sleeper ex-tty
	local o; o="$(with_pty "$CTRD_DIR/ctr -a $SOCK -n $NS task exec -t --exec-id e1 ex-tty sh -c '[ -t 0 ] && echo exec-tty'" | tr -d '\r')"
	assert_contains "$o" exec-tty "exec tty"
	stop_sleeper ex-tty
}

t_exec_missing_binary() {
	start_sleeper ex-missing
	local r; r="$(rc ctr task exec --exec-id e1 ex-missing /no/such/binary)"
	[ "$r" != 0 ] || fail "exec of a missing binary succeeded"
	record exec_missing_rc "$r"
	record exec_missing "$(tail -1 "$TDIR/cmd.log" | sed 's/^ctr: //')"
	stop_sleeper ex-missing
}

t_exec_duplicate_id() {
	start_sleeper ex-dup
	ctr task exec -d --exec-id same ex-dup sleep 1000 >/dev/null 2>&1 &
	wait_for 10 sh -c "$CTRD_DIR/ctr -a $SOCK -n $NS task ps ex-dup | grep -q ."
	sleep 1
	local r; r="$(rc ctr task exec --exec-id same ex-dup true)"
	[ "$r" != 0 ] || fail "duplicate exec id accepted"
	record exec_duplicate "$(tail -1 "$TDIR/cmd.log" | sed 's/^ctr: //')"
	stop_sleeper ex-dup
}

t_exec_kill() {
	start_sleeper ex-kill
	ctr task exec --exec-id long ex-kill sh -c 'trap "exit 9" TERM; while :; do sleep 0.1; done' >/dev/null 2>&1 &
	local bg=$!
	sleep 2
	ctr task kill --exec-id long -s TERM ex-kill
	local r=0; wait "$bg" || r=$?
	assert_eq "$r" 9 "exec exit after TERM"
	stop_sleeper ex-kill
}

t_exec_after_exit_fails() {
	ctr_run -d "$IMAGE" ex-dead true
	wait_for 10 is_status ex-dead STOPPED
	local r; r="$(rc ctr task exec --exec-id e1 ex-dead true)"
	[ "$r" != 0 ] || fail "exec into a stopped task succeeded"
	record exec_stopped "$(tail -1 "$TDIR/cmd.log" | sed 's/^ctr: //')"
	ctr task delete ex-dead >/dev/null 2>&1 || true
	ctr container delete ex-dead
}

t_execs_killed_with_init() {
	start_sleeper ex-orphan
	ctr task exec -d --exec-id bg ex-orphan sleep 1000 >/dev/null 2>&1 || true
	sleep 1
	ctr task kill -s KILL ex-orphan
	wait_for 10 is_status ex-orphan STOPPED
	assert_eq "$(task_delete_status ex-orphan)" 137 "init exit"
	ctr container delete ex-orphan
}

t_many_execs() {
	start_sleeper ex-many
	local i
	for i in $(seq 1 30); do
		assert_eq "$(ctr task exec --exec-id "e$i" ex-many sh -c "echo $i")" "$i" "exec $i"
	done
	local spid; spid="$(shim_pids_here)"
	record shim_fd_count_after_30_execs "$(ls "/proc/$spid/fd" | wc -l)"
	stop_sleeper ex-many
}
