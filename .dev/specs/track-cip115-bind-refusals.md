# track/cip115-bind-refusals: make a refused bind visible (research)

First read `.dev/specs/track-cip115-common.md`. Scope: the last bullet of
CIP-115 §3.4. This is research: no change to product code.

systemd's `SocketBindDeny=` refuses a bind with `EPERM` and logs nothing. We
want a journal line with the unit, the protocol and the port.

Compare the candidates by trying them on this kernel (6.18) and systemd (262):
a BPF program of our own beside systemd's, a tracepoint or audit rule, a seccomp
notifier, and anything simpler you find. For each: does it see the refusal
itself, does it name the unit, what privilege and which long-running process
does it need, what does it cost per allowed bind, and how much code is it?
Say plainly when "no mechanism is worth it" is the best answer, and what a
cheaper substitute would show the operator.

Product: `.dev/probes/bind-refusals.*`, a runnable proof for the best
candidate that cleans up after itself, and a report of at most one page in the
PR text with your recommendation. Use throwaway transient units with a unique
name; touch no existing unit, and load nothing that outlives the probe.
