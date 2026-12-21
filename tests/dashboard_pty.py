"""Drive the compiled dashboard in a Linux PTY against a private SSH fixture."""
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import tempfile
import termios
import time

NRG = Path(__file__).resolve().parents[1] / 'target/debug/nrg'


def main():
    with tempfile.TemporaryDirectory() as name:
        root = Path(name)
        (root/'.energize').mkdir()
        state = {'shop.version': 'v1', 'shop.image': 'shop:v1',
                 'shop.target.blue': 'localhost:3300', 'shop.target.green': 'localhost:4400',
                 'shop.transition.green': '{}'}
        (root/'.energize/state.json').write_text(json.dumps({'version': 1, 'data': state}))
        ssh = root/'ssh'
        ssh.write_text(r"""#!/bin/sh
for arg do host=$cmd; cmd=$arg; done
echo "$host" >> calls
case "$host" in blue) port=3300 ;; green) port=4400 ;; *) exit 1 ;; esac
case "$cmd" in
  *" logs "*)
    echo $$ > pid
    printf 'line from %s\n' "$host"
    printf 'unsafe\033[2J\n' >&2
    exec sleep 40 ;;
  *" inspect "*)
    printf 'true|healthy|shop:v1|{"3000/tcp":[{"HostIp":"127.0.0.1","HostPort":"%s"}]}\n' "$port" ;;
  *"/id/shop"*)
    printf '{"@id":"shop","handle":[{"handler":"reverse_proxy","upstreams":[{"dial":"localhost:%s"}]}]}\n' "$port" ;;
  *) exit 1 ;;
esac
""")
        ssh.chmod(0o700)
        env = {k: v for k, v in os.environ.items() if not k.startswith('NRG_')}
        env['PATH'] = str(root) + ':' + env['PATH']
        cmd = [NRG, 'dashboard', 'shop']
        output = subprocess.check_output(cmd + ['--host', 'blue', '--once'], cwd=root, env=env)
        assert b'blue' in output and b'green' not in output
        assert set((root/'calls').read_text().splitlines()) == {'blue'}
        output = subprocess.check_output(cmd + ['--alerts', '--once', '--offline'], cwd=root, env=env)
        assert b'green' in output and b'blue' not in output
        master, slave = pty.openpty()
        termios.tcsetwinsize(slave, (24, 110))
        settings = termios.tcgetattr(slave)
        proc = subprocess.Popen(cmd, cwd=root, env=env, stdin=slave, stdout=slave,
                                stderr=slave, start_new_session=True)

        def expect(*patterns):
            data = b''
            end = time.monotonic() + 6
            while time.monotonic() < end:
                if select.select([master], [], [], .2)[0]:
                    data += os.read(master, 16384)
                if all(p in data for p in patterns):
                    return
            raise AssertionError((patterns, data[-700:]))

        def stopped():
            try:
                os.kill(int((root/'pid').read_text()), 0)
            except ProcessLookupError:
                return
            raise AssertionError("SSH log process survived")

        try:
            expect(b'localhost:3300', b'1 alerts')
            os.write(master, b'l')
            expect(b'line from blue', br'unsafe\u{1b}[2J')
            os.write(master, b'j')
            expect(b'localhost:4400')
            stopped()
            os.write(master, b'a')
            expect(b'ALERTS ONLY', b'PENDING')
            os.write(master, b'r')
            expect(b'Refreshing...')
            os.write(master, b'l')
            expect(b'line from green')
            os.write(master, b'q')
            assert proc.wait(timeout=4) == 0
            stopped()
            assert settings == termios.tcgetattr(slave)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(master)
            os.close(slave)
        print('PASS dashboard filtering, refresh, logs, SSH cleanup and terminal restoration')


if __name__ == '__main__':
    main()
