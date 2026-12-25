# Receive the sealed image once on the private diagnostic socket. The worker
# inherits stderr for diagnostics and the optional queued media descriptor.
# stdin and stdout remain available for the provider or consumer protocol.
# In this fresh interpreter, discard every unrelated inherited descriptor.
import os
import resource
import socket
import sys

os.closerange(3, 2**31 - 1)
channel = socket.socket(fileno=2)
marker, images, _, _ = socket.recv_fds(channel, 1, 1)
channel.detach()
if marker != b"I" or len(images) != 1:
    sys.exit("missing verified worker image")
if images[0] != 3:
    os.dup2(images[0], 3)
    os.close(images[0])
os.set_inheritable(3, True)
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
args = sys.argv[1:]
if args[0] == "--account":
    uid, gid = map(int, args[1:3])
    args = args[3:]
    if os.geteuid() == 0:
        os.setgroups([])
        os.setresgid(gid, gid, gid)
        os.setresuid(uid, uid, uid)
        if os.getgroups():
            sys.exit("worker retained supplementary groups")
    if os.getresuid() != (uid,) * 3 or os.getresgid() != (gid,) * 3:
        sys.exit("worker account setup failed")
if args[0] == "--encoder":
    config = json.loads(args[1])
    args = args[2:]
    try:
        gpu_args = encoder_mounts(config)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        # Device availability is local to this encoder. Keep software fallback
        # and other session providers available. This is a pre-exec diagnostic.
        emit_encoder_warning(str(error))
    else:
        at = args.index("--remount-ro")
        args[at:at] = gpu_args
os.execv("/usr/bin/bwrap", ["bwrap", *args])
