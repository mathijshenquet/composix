#!/usr/bin/env bash
# Prototype of the target rules in cips/accepted/0116-blue-green.md: can systemd hooks keep them without a daemon?
# Runs throwaway units on this host (needs sudo, about 35 s), asserts each step, and removes everything it made.
set -euo pipefail
name=cixhook$$; dir=/run/$name; bin=/run/current-system/sw/bin; fail=0
cleanup() {
  sudo -n systemctl stop "$name@blue" "$name@green" 2>/dev/null || true
  sudo -n systemctl stop "system-$name.slice" 2>/dev/null || true
  sudo -n rm -f "/run/systemd/system/${name:?}@.service"; sudo -n systemctl daemon-reload
  sudo -n systemctl reset-failed "$name@*" 2>/dev/null || true
  sudo -n rm -rf "/run/${name:?}"
}
trap cleanup EXIT
sudo -n mkdir -p "$dir"
sudo -n tee "$dir/hook" >/dev/null <<EOF
export PATH=$bin; cd $dir; exec 9>lock; flock 9
me=\$2; [ \$me = blue ] && other=green || other=blue
target=\$(cat target); candidate=\$(cat candidate 2>/dev/null)
case \$1 in
  condition) { [ "\$target" = \$me ] || [ "\$candidate" = \$me ]; } && touch alive.\$me ;;
  ready) [ "\$target" = \$me ] || { echo \$me >target; rm -f candidate; } ;;
  stopped)
    [ "\$candidate" = \$me ] && rm -f candidate
    # Not ActiveState of the other: that can lag behind what its own hooks just decided.
    rm -f alive.\$me; [ -e alive.\$other ] && alive=yes || alive=no; job=\$(systemctl show -P Job $name@\$me)
    echo "\$me \$SERVICE_RESULT \$EXIT_CODE/\$EXIT_STATUS other=\$alive job=\$job" >>log
    # A job means somebody asked for the stop: an operator, or a shutdown. An exit before READY is a "protocol" failure to systemd.
    # Lack of memory stops a service by SIGTERM, so its status can be 0 too: the result tells.
    if [ "\$target" = \$me ] && [ "\$EXIT_CODE/\$EXIT_STATUS" = exited/0 ] && [[ \$SERVICE_RESULT = success || \$SERVICE_RESULT = protocol ]] && [ \$alive = yes ] &&
      { [ -z "\$job" ] || [ "\$SERVICE_RESULT" = protocol ]; }; then echo \$other >target; rm -f candidate; fi ;;
esac
EOF
sudo -n tee "$dir/app" >/dev/null <<EOF
export PATH=$bin; cd $dir; trap 'exit 0' TERM
while :; do
  if [ -e \$1.ready ]; then rm \$1.ready; systemd-notify --ready; fi
  if [ -e \$1.oom ]; then rm \$1.oom; (echo 1000 >/proc/self/oom_score_adj; exec tail /dev/zero) & fi
  if [ -e \$1.exit ]; then code=\$(cat \$1.exit); rm \$1.exit; exit \$code; fi
  sleep 0.1
done
EOF
sudo -n tee "/run/systemd/system/$name@.service" >/dev/null <<EOF
[Unit]
StartLimitIntervalSec=0
[Service]
Type=notify
NotifyAccess=all
TimeoutStartSec=infinity
ExecCondition=$bin/bash $dir/hook condition %i
ExecStart=$bin/bash $dir/app %i
ExecStartPost=$bin/bash $dir/hook ready %i
ExecStopPost=$bin/bash $dir/hook stopped %i
Restart=always
MemoryMax=40M
MemorySwapMax=0
RestartSec=300ms
EOF
sudo -n systemctl daemon-reload
put() { echo "${2:-}" | sudo -n tee "$dir/$1" >/dev/null; }
run() { sudo -n systemctl start --no-block "$name@$1"; sleep .6; }
candidate() { put candidate "$1"; run "$1"; }
is() { # WHAT TARGET BLUE GREEN
  local got; got="$(cat "$dir/target") $(systemctl is-active "$name@blue" || true) $(systemctl is-active "$name@green" || true)"
  if [ "$got" = "$2 $3 $4" ]; then echo "ok    $1"; else echo "WRONG $1: $got, expected $2 $3 $4"; fail=1; fi
}
put target blue; run blue; put blue.ready; sleep .5;   is "first start" blue active inactive
candidate green;                                       is "candidate catches up" blue active activating
put blue.exit 1; sleep 1; put blue.ready; sleep .5;    is "target crashed meanwhile and came back" blue active activating
put blue.oom; sleep 1.5; put blue.ready; sleep .5;     is "target out of memory: it comes back" blue active activating
put green.ready; sleep .6;                             is "candidate READY: it is the target" green active active
put blue.exit 1; sleep 1;                              is "old one crashed while watching: stays down" green inactive active
candidate blue; put blue.exit 1; sleep 1;              is "candidate crashed: stays down" green inactive active
candidate blue; put blue.ready; sleep .6;              is "next handover" blue active active
put blue.exit 1; sleep .9; put blue.exit 0; sleep 1;   is "new one crashed, came back, lease was taken, exit 0" green inactive active
candidate blue; put green.exit 0; sleep 1.2;           is "old one gone just before READY" blue activating inactive
put blue.ready; sleep .5; candidate green; put green.ready; sleep .6
sudo -n systemctl stop "$name@green"; sleep .4;        is "operator stops the target: it stays the target" green active inactive
# Here green is the target and down, blue is transient and up.
sudo -n systemctl stop "$name@blue"; run green; put green.ready; sleep .5
put green.exit 0; sleep 1;                             is "target exits 0 and nobody else lives: it restarts" green inactive activating
put green.ready; sleep .5; candidate blue; put blue.ready; sleep .6
# A race, so many times: both leave within the same 0.1 s.
bad=0; rounds=${ROUNDS:-10}
for _ in $(seq "$rounds"); do
  target=$(cat "$dir/target"); [ "$target" = blue ] && other=green || other=blue
  put "$target.ready"; candidate "$other"; put "$other.ready"; sleep .4
  put blue.exit 0; put green.exit 0; sleep 1.1
  target=$(cat "$dir/target"); [ "$target" = blue ] && other=green || other=blue
  state="$(systemctl is-active "$name@$target" || true) $(systemctl is-active "$name@$other" || true)"
  if [ "$state" != "activating inactive" ]; then bad=$((bad + 1)); echo "      target $target: $state"; sudo -n systemctl start --no-block "$name@$target"; sleep .5; fi
done
if [ $bad = 0 ]; then echo "ok    both exit 0 at once, $rounds times: the target comes back"; else echo "WRONG both exit 0 at once: $bad of $rounds"; fail=1; fi
cat "$dir/log"; exit $fail
