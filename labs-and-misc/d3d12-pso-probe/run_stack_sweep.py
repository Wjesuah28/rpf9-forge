#!/usr/bin/env python3
"""Run independent synthetic PSO stack experiments and retain evidence."""
import argparse
import csv
import hashlib
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

SHADER = 'complexity-2048-O3.dxil'
EXPECTED = 'expected-2048.bin'
REQUIRED = {'DEVICE_OK', 'ROOT_OK', 'PSO_OK', 'DISPATCH_OK', 'READBACK_OK', 'NUMERIC_VALIDATION_PASS'}


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def logged(cmd, log, env, timeout, cwd):
    with log.open('wb') as f:
        try:
            return subprocess.run([str(x) for x in cmd], stdout=f, stderr=subprocess.STDOUT,
                                  cwd=cwd, env=env, timeout=timeout, check=False).returncode
        except subprocess.TimeoutExpired:
            f.write(b'\nRUNNER_TIMEOUT\n')
            return 124
        except OSError as exc:
            f.write(f'\nRUNNER_ERROR: {exc}\n'.encode())
            return 125


def classify(rc, text):
    lines = set(text.splitlines())
    timing = re.findall(r'^TIMING_PSO_MS=([0-9]+(?:\.[0-9]+)?)\s*$', text, re.MULTILINE)
    adapter = re.search(r'^ADAPTER_OK vendor=0x10de\b', text, re.MULTILINE)
    if rc == 0 and REQUIRED <= lines and len(timing) == 1 and adapter:
        return 'PASS', timing[0]
    if rc != 0 and 'stack overflow' in text.lower():
        return 'STACK_OVERFLOW', '-'
    if rc == 124:
        return 'TIMEOUT', '-'
    return 'FAIL', '-'


def winpath(p):
    return 'Z:' + str(p.resolve()).replace('/', '\\')


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--lab', required=True, type=Path)
    p.add_argument('--exe', required=True, type=Path)
    p.add_argument('--wine', required=True, type=Path)
    p.add_argument('--prefix', required=True, type=Path)
    p.add_argument('--case-dir', type=Path)
    p.add_argument('--icd', type=Path, default=Path('/usr/share/vulkan/icd.d/nvidia_icd.json'))
    p.add_argument('--dxv', default='dxv')
    p.add_argument('--repeats', type=int, default=1)
    p.add_argument('--timeout', type=int, default=120)
    p.add_argument('--dump', action='store_true', help='separate diagnostic experiment; not a root-cause test')
    a = p.parse_args()
    if not 1 <= a.repeats <= 10 or not 1 <= a.timeout <= 600:
        p.error('repeats 1–10, timeout 1–600 seconds')
    lab, exe, wine, prefix, icd = (x.resolve() for x in (a.lab,a.exe,a.wine,a.prefix,a.icd))
    root = lab / 'root.bin'
    runs = lab / 'runs'
    for path in (root, exe, wine, icd):
        if not path.is_file():
            p.error(f'missing file: {path}')
    if not prefix.is_dir() or not runs.is_dir():
        p.error('missing Wine prefix or laboratory runs directory')
    dxv = shutil.which(a.dxv)
    if not dxv:
        p.error('dxv not found; supply --dxv path')
    if a.case_dir:
        case = a.case_dir.resolve()
    else:
        candidates = [d for d in runs.iterdir() if d.is_dir() and (d/SHADER).is_file() and (d/EXPECTED).is_file()]
        if not candidates:
            p.error('no complete 2048-O3 fixture set found; use --case-dir')
        case = max(candidates, key=lambda d: (d/SHADER).stat().st_mtime_ns)
    shader, expected = case/SHADER, case/EXPECTED
    if not shader.is_file() or not expected.is_file() or expected.stat().st_size != 256:
        p.error('invalid shader or CPU reference')
    out = Path(tempfile.mkdtemp(prefix='rpf9-stack-', dir=runs))
    files = (root, shader, expected, exe)
    original = {path: digest(path) for path in files}
    print(f'CASE_DIR={case}\nRESULTS={out}', flush=True)
    (out/'inputs.txt').write_text('\n'.join(f'{h}  {path}' for path,h in original.items())+'\n', encoding='utf-8')
    validation = out/'validation.dxil'
    shutil.copyfile(shader, validation)
    if logged([dxv, validation], out/'dxv.log', None, a.timeout, out):
        print('DXV_FAIL; see log')
        return 1
    env = dict(os.environ)
    for key in ('VKD3D_SHADER_OVERRIDE','VKD3D_SHADER_DUMP_PATH','VKD3D_QA_HASHES','VICTORY_D3D12_DEBUG','VK_ICD_FILENAMES'):
        env.pop(key,None)
    env.update({'WINEPREFIX':str(prefix),'WINEDLLOVERRIDES':'d3d12,d3d12core,dxgi,d3dcompiler_47=n',
                'VK_DRIVER_FILES':str(icd),'VK_LOADER_LAYERS_DISABLE':'*MANGOHUD*','MANGOHUD':'0',
                '__NV_PRIME_RENDER_OFFLOAD':'1','__VK_LAYER_NV_optimus':'NVIDIA_only',
                'DXVK_FILTER_DEVICE_NAME':'NVIDIA','VKD3D_FILTER_DEVICE_NAME':'NVIDIA',
                'VKD3D_SHADER_CACHE_PATH':'0','VKD3D_CONFIG':'','VKD3D_DEBUG':'info',
                'RPF9_EXPECT_VENDOR':'0x10de'})
    # Do not change the global environment or the source fixtures.
    keys = ('WINEPREFIX','WINEDLLOVERRIDES','VK_DRIVER_FILES','VKD3D_SHADER_CACHE_PATH','VKD3D_CONFIG','VKD3D_FILTER_DEVICE_NAME','VKD3D_DEBUG','RPF9_EXPECT_VENDOR')
    (out/'environment.txt').write_text('\n'.join(f'{key}={env[key]}' for key in keys)+f'\nDUMP={a.dump}\nWINE={wine}\n',encoding='utf-8')
    all_pass = True
    with (out/'summary.tsv').open('w',newline='',encoding='utf-8') as f:
        writer = csv.writer(f,delimiter='\t',lineterminator='\n')
        header = ['repeat','stack_kib','exit','pso_ms','dump_files','status']
        writer.writerow(header)
        print('\t'.join(header),flush=True)
        for repeat in range(1,a.repeats+1):
            for kib in (1024,2048,4096,8192):
                run_env = dict(env,RPF9_PSO_STACK_KIB=str(kib))
                name = f'r{repeat}-stack-{kib}'
                dump = out/f'{name}-dump'
                if a.dump:
                    dump.mkdir()
                    run_env['VKD3D_SHADER_DUMP_PATH'] = str(dump)
                log = out/f'{name}.log'
                rc = logged([wine,exe,winpath(root),winpath(shader),winpath(expected)],log,run_env,a.timeout,out)
                text = log.read_text(errors='replace')
                status,timing = classify(rc,text)
                if a.dump:
                    count = sum(x.is_file() for x in dump.rglob('*'))
                else:
                    count = '-'
                row = [repeat,kib,rc,timing,count,status]
                writer.writerow(row)
                f.flush()
                print('\t'.join(map(str,row)),flush=True)
                # 1 MiB may pass or explicitly reproduce the overflow. Any other failure is inconclusive.
                all_pass &= status == 'PASS' or (kib == 1024 and status == 'STACK_OVERFLOW')
    intact = all(digest(path)==h for path,h in original.items())
    print('INPUT_INTEGRITY=' + ('PASS' if intact else 'FAIL'))
    print('RESULTS=' + str(out))
    print('SWEEP_COMPLETE' if all_pass and intact else 'SWEEP_INCONCLUSIVE_OR_FAIL')
    return 0 if all_pass and intact else 1


if __name__ == '__main__':
    raise SystemExit(main())
