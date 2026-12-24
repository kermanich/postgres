"""A name server for the test: names.py <own address> <upstream> <name>=<address>... Everything else is asked upstream.
Lines `<name>=<address>` in /root/names win. The file is read for each question, so a name can move."""
import os, socket, sys, threading

upstream, known = sys.argv[2], dict(a.split("=") for a in sys.argv[3:])
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind((sys.argv[1], 53))


def answer(q, who):
    i, name = 12, []
    while q[i]:
        name.append(q[i + 1:i + 1 + q[i]].decode())
        i += 1 + q[i]
    question, kind = q[12:i + 5], q[i + 1:i + 3]
    now = open("/root/names").read().split() if os.path.exists("/root/names") else []
    at = (known | dict(a.split("=") for a in now)).get(".".join(name).lower())
    if at is None:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as u:
            u.settimeout(4)
            u.sendto(q, (upstream, 53))
            return s.sendto(u.recv(4096), who)
    a = b"\xc0\x0c\0\1\0\1\0\0\0\1\0\4" + socket.inet_aton(at) if kind == b"\0\1" else b""
    s.sendto(q[:2] + b"\x85\x80\0\1" + (b"\0\1" if a else b"\0\0") + b"\0\0\0\0" + question + a, who)


while True:
    q, who = s.recvfrom(4096)
    threading.Thread(target=answer, args=(q, who), daemon=True).start()
