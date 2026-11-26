# rpf9-forge-linux

Monorepo Linux (CachyOS / Fish) para tooling y pruebas de compatibilidad.

## Herramientas disponibles

| Herramienta | Funcion |
|---|---|
| tools-rust/bin-inspect | Inspeccion binaria de solo lectura |
| tools-python/generate_fixture.py | Generacion de fixtures sinteticos |
| scripts/fish/check-env.fish | Verificacion del entorno |
| scripts/fish/validate-tools.fish | Validacion integral local |

## Preparacion del entorno Python

```fish
cd tools-python
python -m venv .venv
source .venv/bin/activate.fish
python -m pip install -r requirements-dev.txt
cd ..
```

## Validacion local

```fish
fish scripts/fish/validate-tools.fish
```

## Integracion continua

GitHub Actions verifica Rust, Python e interoperabilidad.

## Documentacion tecnica

- [Baseline D3D12 compute](labs-and-misc/d3d12-compute-baseline.md)

## Alcance actual

Herramientas independientes y pruebas con datos sinteticos.
La compatibilidad integral del port permanece pendiente.
