#!/usr/bin/env python3
"""MuPDF, through PyMuPDF, draws every page of a PDF (up to 30) at 36, 72 and 150 dpi, for verify_render.py: how it
scales an image depends on the size it is drawn at. Prints one line of JSON: the page count, and for each page the
MD5 of its pixels at each size, or 'failed: ...' for a size it could not draw.

  verify_mupdf.py FILE.pdf       Run with python3 -I: the file is untrusted."""
import hashlib, json, sys
import pymupdf

pymupdf.TOOLS.mupdf_display_errors(False)
pymupdf.TOOLS.mupdf_display_warnings(False)


def draw(doc, i, dpi):
    try:
        p = doc[i].get_pixmap(dpi=dpi)
        return hashlib.md5(b'%d %d ' % (p.width, p.height) + p.samples).hexdigest()
    except Exception as e:
        return f'failed: {type(e).__name__}: {e}'[:200]


try:
    doc = pymupdf.open(sys.argv[1], filetype='pdf')
    res = {'count': len(doc), 'pages': [[draw(doc, i, dpi) for dpi in (36, 72, 150)] for i in range(min(len(doc), 30))]}
except Exception as e:
    res = {'error': f'{type(e).__name__}: {e}'.replace(sys.argv[1], 'FILE')[:200]}
print(json.dumps(res))
