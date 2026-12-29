"""Sphinx configuration for the corefarm documentation."""

import os
import pathlib
import subprocess

ROOT = pathlib.Path(__file__).resolve().parent.parent

project = "corefarm"
author = "corefarm contributors"
copyright = "corefarm contributors"

def _version():
    """The version of this build, from the git tags."""
    given = os.environ.get("COREFARM_BUILD_VERSION")
    if given:
        return given
    try:
        script = ["sh", str(ROOT / "packaging" / "version.sh")]
        return subprocess.run(script, check=True, capture_output=True, text=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return "0.0.0"  # without git


release = version = _version()

extensions = ["sphinx_copybutton"]

exclude_patterns = ["_build"]
nitpicky = True

html_theme = "sphinx_rtd_theme"
html_title = f"corefarm {release}"
html_logo = "../docs/logo-dark.svg"
html_favicon = "../docs/icon.svg"
html_static_path = ["_static"]
html_css_files = ["custom.css"]
html_theme_options = {
    "logo_only": True,
    "navigation_depth": 3,
    "collapse_navigation": False,
}
html_context = {
    "display_github": True,
    "github_user": "thorsten-klein",
    "github_repo": "corefarm",
    "github_version": "develop",
    "conf_py_path": "/doc/",
}

copybutton_prompt_text = r"\$ "
copybutton_prompt_is_regexp = True
copybutton_only_copy_prompt_lines = False

# PDF (``sphinx-build -M latexpdf``), attached to every release. XeLaTeX with
# DejaVu fonts, because the diagrams use box-drawing characters.
latex_engine = "xelatex"
latex_use_xindy = False
latex_documents = [("index", "corefarm.tex", f"corefarm {release} documentation", author, "manual")]
latex_elements = {
    "fontpkg": r"""
\setmainfont{DejaVu Serif}
\setsansfont{DejaVu Sans}
\setmonofont{DejaVu Sans Mono}[Scale=0.85]
""",
    "papersize": "a4paper",
    "pointsize": "10pt",
}
