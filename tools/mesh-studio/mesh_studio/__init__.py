"""mesh-studio: pipeline locale da immagine a mesh e da mesh a mesh pulita.

Il pacchetto espone l'orchestrazione usata dalla CLI ``python -m mesh_studio``.
Gli stadi pesanti (generazione, retopologia, texture, upscaling, divisione in
parti) restano processi o moduli separati: qui si compone solo la catena.
"""

from .pipeline import (
    MANIFEST_NAME,
    TARGET_MAX,
    TARGET_MAX_HIGH_DETAIL,
    TARGET_MIN,
    VERSION,
    Options,
    Pipeline,
    PipelineError,
    StageError,
    UsageError,
    validate_request,
)

__version__ = VERSION

__all__ = [
    "MANIFEST_NAME",
    "TARGET_MAX",
    "TARGET_MAX_HIGH_DETAIL",
    "TARGET_MIN",
    "VERSION",
    "Options",
    "Pipeline",
    "PipelineError",
    "StageError",
    "UsageError",
    "validate_request",
    "__version__",
]
