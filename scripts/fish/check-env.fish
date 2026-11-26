#!/usr/bin/env fish
echo "=== Entorno rpf9-forge (CachyOS / Fish) ==="
for cmd in cargo rustc cargo-xwin python3 git gh rg fd
    if command -q $cmd
        echo "[OK]    $cmd -> "(command -v $cmd)
    else
        echo "[FALTA] $cmd"
    end
end
if command -q nvidia-smi
    nvidia-smi --query-gpu=name,driver_version,memory.total --format=csv,noheader
end
