"""Linux release test using real OpenSSH, Docker, HTTP backends and Caddy.

Run with python3 tests/fleet_e2e.py after cargo build. Two isolated SSH aliases
use sshd -i over private pipes. No SSH listener or system configuration changes.
Both share one Docker daemon. The adapter scopes container names and lock paths,
uses locally imported images and assigns independent Caddy admin and HTTP ports.
"""
from contextlib import ExitStack
from pathlib import Path
import io
import json
import os
import secrets
import shutil
import socket
import subprocess as sp
import tarfile
import tempfile
import time
import urllib.request

NRG = Path(__file__).resolve().parents[1] / 'target/debug/nrg'
HOSTS = ('blue', 'green')
SERVICE = 'fleet' + secrets.token_hex(5)


def checked(*args, **kw):
    return sp.run(args, check=True, stdout=sp.PIPE, **kw).stdout.decode().strip()


def port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


def image(version, metric, app_port):
    archive = io.BytesIO()
    with tarfile.open(fileobj=archive, mode='w') as tar:
        tar.add(Path(shutil.which('busybox')).resolve(), arcname='busybox')
        for path, data in [('up', version), ('metric', metric)]:
            entry = tarfile.TarInfo('www/' + path)
            entry.size = len(data)
            tar.addfile(entry, io.BytesIO(data.encode()))
    cmd = json.dumps(['/busybox', 'httpd', '-f', '-p', str(app_port), '-h', '/www'])
    checked('docker', 'import', '--change', 'CMD ' + cmd, '-', SERVICE + ':' + version,
            input=archive.getvalue())


def cleanup():
    for host in HOSTS:
        prefix = SERVICE + '-' + host + '-web'
        names = checked('docker', 'ps', '-a', '--format', '{{.Names}}').splitlines()
        for name in names:
            if name == prefix or name.startswith(prefix + '-'):
                sp.run(['docker', 'rm', '-f', name], stdout=sp.DEVNULL)
    for version in ('v1', 'bad', 'v2'):
        sp.run(['docker', 'image', 'rm', SERVICE + ':' + version], stdout=sp.DEVNULL)


def host_setup(root, host, stack):
    admin, public = port(), port()
    while public == admin:
        public = port()
    home = root / host
    home.mkdir()
    cfg = {'admin': {'listen': f'127.0.0.1:{admin}'}, 'apps': {'http': {'servers': {
        'srv0': {'listen': [f'127.0.0.1:{public}'], 'routes': []}}}}}
    (home/'config.json').write_text(json.dumps(cfg))
    log = stack.enter_context((home/'caddy.log').open('w'))
    caddy = sp.Popen(['caddy', 'run', '--config', home/'config.json'], stderr=log, stdout=log,
                     env={**os.environ, 'HOME': str(home), 'XDG_CONFIG_HOME': str(home),
                          'XDG_DATA_HOME': str(home)})
    stack.callback(caddy.wait, timeout=10)
    stack.callback(caddy.terminate)
    for _ in range(60):
        try:
            with socket.create_connection(('127.0.0.1', admin), timeout=.2):
                break
        except OSError:
            time.sleep(.1)
    else:
        raise AssertionError((home/'caddy.log').read_text())
    # No shell on the network. Only a temporary key is authorized, with an
    # inetd-style server per private SSH transport and a per-host forced command.
    sshd = root / ('sshd-' + host)
    sshd.write_text(f"""HostKey {root}/hostkey
AuthorizedKeysFile {root}/client.pub
LogLevel ERROR
UsePAM yes
PasswordAuthentication no
KbdInteractiveAuthentication no
DisableForwarding yes
PermitTTY no
PermitUserRC no
ForceCommand {home}/dispatch
""")
    wrapper = home / 'dispatch'
    wrapper.write_text(f'''#!/usr/bin/env python3
import os
from pathlib import Path
cmd = os.environ["SSH_ORIGINAL_COMMAND"]
cmd = cmd.replace("/tmp/nrg-deploy-lock-", "{home}/lock-")
cmd = cmd.replace("{SERVICE}-web", "{SERVICE}-{host}-web")
cmd = cmd.replace("localhost:2019", "127.0.0.1:{admin}")
cmd = cmd.replace('":443"', '"127.0.0.1:{public}"')
cmd = cmd.replace("BLOCK_BATCH", "{home}/block")
cmd = cmd.replace("METRIC_URL", "http://127.0.0.1:{public}/metric")
if cmd.startswith("docker stop -t "):
    cmd = cmd.replace("stop -t '30'", "stop -t '1'")
if cmd.startswith("docker pull "):
    cmd = cmd.replace("docker pull ", "docker image inspect ")
if cmd.startswith("docker inspect ") and cmd.endswith("'caddy'"):
    cmd = "curl -fsS http://127.0.0.1:{admin}/config/ >/dev/null && echo true"
if cmd.startswith("nc -z") and int(cmd.split()[-1]) % 2 != {HOSTS.index(host)}:
    # Each host has a separate half of the same port pool.
    raise SystemExit(0)
if cmd.startswith("docker rm ") and "-web-old" in cmd and Path("{home}/fail-cleanup").exists():
    raise SystemExit(1)
os.execv("/bin/sh", ["sh","-c",cmd])
''')
    wrapper.chmod(0o700)
    return public


def main():
    # Keep SSH control socket paths short and key files under a private parent.
    sshd = '/usr/sbin/sshd'
    if os.environ.get('NRG_TEST_SSHD_SUDO') == '1':
        sshd = 'sudo -n ' + sshd
    with tempfile.TemporaryDirectory(prefix='nrg-fleet-',dir=Path.home()) as name, ExitStack() as stack:
        root = Path(name)
        for key in ('hostkey', 'client'):
            checked('ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', root/key)
        (root/'known').write_text('blue,green ' + (root/'hostkey.pub').read_text())
        (root/'config').write_text(f"""Host blue green
    IdentityFile {root}/client
    IdentitiesOnly yes
    UserKnownHostsFile {root}/known
    ProxyCommand {sshd} -i -f {root}/sshd-%h -e
""")
        ssh = root/'ssh'
        ssh.write_text(f'#!/bin/sh\nexec /usr/bin/ssh -F {root}/config "$@"\n')
        ssh.chmod(0o700)
        app_port = 4000 + secrets.randbelow(4000)
        ports = {h: host_setup(root, h, stack) for h in HOSTS}
        for host in HOSTS:
            checked(ssh, '-o', 'BatchMode=yes', host, 'true',timeout=10)
        stack.callback(cleanup)
        for version in ('v1', 'bad', 'v2'):
            image(version, '0.9' if version == 'bad' else '0.01', app_port)
        (root/'Energize.rhai').write_text('''import "std/deploy" as d;
fn ship(version) {
    d::deploy(["blue","green"],"SERVICE:"+version,"SERVICE",#{
        container_port:PORT, skip_build:true, skip_push:true, health_attempts:6,
        health_interval:1, parallelism:2, batch_size:2,
        metric:#{command:"curl -fsS METRIC_URL",max:0.1}
    });
}
fn late_failure() {
    d::deploy(["blue","green"],"SERVICE:bad","SERVICE",#{
        container_port:PORT, skip_build:true, skip_push:true, health_attempts:6,
        health_interval:1, parallelism:2,
        verification:#{duration:4,interval:2,failures:2,command:"curl -fsS METRIC_URL | grep -q 0.01"}
    });
}
fn resume() {
    d::deploy(["blue","green"],"SERVICE:v2","SERVICE",#{
        container_port:PORT, skip_build:true, skip_push:true, health_attempts:6,
        health_interval:1, resume_id:"fixture", batch_size:1, pre_deploy_cmd:"test ! -f BLOCK_BATCH"
    });
}'''.replace('SERVICE', SERVICE).replace('PORT', str(app_port)))
        env = {k:v for k,v in os.environ.items() if not k.startswith('NRG_')}
        env.update(PATH=f'{root}:' + env['PATH'], NRG_SSH_CONTROL_PATH=str(root/'mux-%h'),
                   NRG_SSH_CONTROL_PERSIST='10s')
        def nrg(*args, ok=True):
            r = sp.run([NRG, *args], cwd=root, env=env, text=True, capture_output=True, timeout=120)
            assert (r.returncode == 0) == ok, (args, r.stdout, r.stderr)
            return r.stdout + r.stderr
        def verify(version):
            for host in HOSTS:
                with urllib.request.urlopen(f'http://127.0.0.1:{ports[host]}/up',timeout=3) as r:
                    assert r.read().decode() == version
            nrg('status', SERVICE, '--check')
        nrg('run', 'ship', 'v1')
        verify('v1')
        assert 'Metric outside allowed range' in nrg('run', 'ship', 'bad', ok=False)
        verify('v1')
        print('PASS two real routes restored after metric failure', flush=True)
        assert 'Verification failed' in nrg('run', 'late_failure', ok=False)
        verify('v1')
        print('PASS final verification window restored both routes', flush=True)
        (root/'green/fail-cleanup').touch()
        nrg('run', 'ship', 'v2')
        nrg('status', SERVICE, '--check', ok=False)
        nrg('reconcile', SERVICE, '--apply', ok=False)
        (root/'green/fail-cleanup').unlink()
        checked('docker', 'rm', SERVICE + '-green-web-old')
        nrg('reconcile', SERVICE, '--apply')
        verify('v2')
        nrg('rollback', SERVICE)
        verify('v1')
        print('PASS blocked cleanup, verified reconciliation and rollback', flush=True)
        (root/'green/block').touch()
        assert 'Pre-deploy command failed on green' in nrg('run', 'resume', ok=False)
        blue = checked('docker', 'inspect', '-f', '{{.Id}}', SERVICE + '-blue-web')
        (root/'green/block').unlink()
        assert 'verified checkpoint' in nrg('run', 'resume')
        verify('v2')
        assert checked('docker', 'inspect', '-f', '{{.Id}}', SERVICE + '-blue-web') == blue
        print('PASS resumed only the unfinished host', flush=True)


if __name__ == '__main__':
    main()
