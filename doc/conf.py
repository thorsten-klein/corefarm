"""Sphinx configuration for the corefarm documentation."""

import os
import pathlib
import subprocess
from xml.sax.saxutils import escape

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
templates_path = ["_templates"]
nitpicky = True

html_theme = "sphinx_rtd_theme"
html_title = "corefarm"  # the version is in the footer
# The one address of each page for search engines, also in copies of these docs.
html_baseurl = "https://thorsten-klein.github.io/corefarm/"
html_logo = "../assets/logo-dark.svg"
html_favicon = "../assets/icon.svg"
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


def _page_url(app, page):
    """The public address of a page. The start page has the short one."""
    return html_baseurl + ("" if page == "index" else app.builder.get_target_uri(page))


def _set_page_url(app, page, template, context, doctree):
    if doctree:
        context["pageurl"] = _page_url(app, page)


def _write_sitemap(app, error):
    """Write sitemap.xml, the list of all pages for search engines."""
    if error or app.builder.name != "html":
        return
    urls = (_page_url(app, page) for page in sorted(app.env.found_docs))
    lines = "".join(f"  <url><loc>{escape(url)}</loc></url>\n" for url in urls)
    (pathlib.Path(app.outdir) / "sitemap.xml").write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n' + lines + "</urlset>\n",
        encoding="utf-8",
    )


def setup(app):
    app.connect("html-page-context", _set_page_url)
    app.connect("build-finished", _write_sitemap)
