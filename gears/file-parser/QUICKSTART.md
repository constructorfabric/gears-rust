# File Parser - Quickstart

Converts various document formats into a unified structured representation. Extracts text, formatting, and metadata from files and returns them as document blocks with inline elements.

**Supported formats:**
- Documents: PDF, DOCX, HTML, plain text, Markdown, log files
- Spreadsheets: XLSX, XLSM, XLSB, XLS
- Presentations: PPTX
- Images: PNG, JPG, JPEG, WebP, GIF (returned as a base64 data URI; no OCR)
- DOC, RTF, ODT, PPT: stub only; the result is a placeholder with a short text or base64 preview

**Input methods:**
- Upload files directly
- Parse from local file paths (restricted to `allowed_local_base_dir`; paths with `..` are always rejected)

Full API documentation: <http://127.0.0.1:8087/cf/docs>

The example server uses the gateway prefix `/cf`. This comes from `gears.api-gateway.config.prefix_path` and is configurable.

## Configuration

`allowed_local_base_dir` is **required**. The gear will refuse to start if it is missing or the path cannot be resolved.

```yaml
gears:
  file-parser:
    config:
      max_file_size_mb: 100
      allowed_local_base_dir: /data/documents
      # Optional: tighter limits for untrusted uploads.
      limits:
        max_pdf_pages: 500
        pdf_timeout: 30s
```

Every key under `limits` is optional; the defaults and the full list are in the crate README.

Only files under this directory (after symlink resolution) are accessible via the `parse-local` endpoints. Paths containing `..` are always rejected regardless of where they point.

## Examples

### List Supported File Types

```bash
curl -s http://127.0.0.1:8087/cf/file-parser/v1/info | python3 -m json.tool
```

**Output:**
```json
{
    "supported_extensions": {
        "plain_text": ["txt", "log", "md"],
        "spreadsheet": ["xlsx", "xls", "xlsm", "xlsb"],
        "html": ["html", "htm"],
        "pptx": ["pptx"],
        "pdf": ["pdf"],
        "docx": ["docx"],
        "image": ["png", "jpg", "jpeg", "webp", "gif"],
        "generic_stub": ["doc", "rtf", "odt", "xls", "xlsx", "ppt", "pptx"]
    }
}
```

The keys are parser ids; their order in the response is not fixed. A file is routed by its extension (from the file name, else the `Content-Type`). When a content detector is enabled and reports a type with a registered parser at or above `detection_confidence_threshold`, the detected type routes the file instead, even when the name says otherwise: a PDF uploaded as `report.xlsx` goes to the PDF parser. When two parsers list the extension used for routing, the one registered first handles it, so `xls`, `xlsx` and `pptx` go to `spreadsheet` and `pptx`, not to `generic_stub`.

### Upload and Parse a File

```bash
echo "Hello, Gears!" > /tmp/test.txt
curl -s -X POST "http://127.0.0.1:8087/cf/file-parser/v1/upload?filename=test.txt" \
  -H "Content-Type: application/octet-stream" \
  --data-binary @/tmp/test.txt | python3 -m json.tool
```

**Output:**
```json
{
    "document": {
        "id": "019bc231-fcfd-7df3-a49c-82174973ec44",
        "title": "test.txt",
        "meta": {
            "source": {"type": "uploaded", "original_name": "test.txt"},
            "content_type": "text/plain"
        },
        "blocks": [
            {
                "type": "code_block",
                "language": null,
                "code": "Hello, Gears!\n"
            }
        ]
    }
}
```

### Parse a Local File

Assumes `allowed_local_base_dir` is set to `/data/documents` and the file exists there.

```bash
curl -s -X POST "http://127.0.0.1:8087/cf/file-parser/v1/parse-local?render_markdown=true" \
  -H "Content-Type: application/json" \
  -d '{"file_path": "/data/documents/report.txt"}' | python3 -m json.tool
```

**Output:**
```json
{
    "document": {
        "id": "019bc232-abcd-7890-b123-456789abcdef",
        "title": "report.txt",
        "meta": {
            "source": {"type": "local_path", "path": "/data/documents/report.txt"},
            "content_type": "text/plain"
        },
        "blocks": [
            {
                "type": "code_block",
                "language": null,
                "code": "Report content here.\n"
            }
        ]
    },
    "markdown": "# report.txt\n\n---\nfilename: report.txt\ncontent-type: text/plain\n---\n\n```\nReport content here.\n```\n\n"
}
```

### Local File Parsing Errors

**Path with `..` component** — always rejected before any filesystem access:

```bash
curl -s -X POST "http://127.0.0.1:8087/cf/file-parser/v1/parse-local" \
  -H "Content-Type: application/json" \
  -d '{"file_path": "/data/documents/../etc/passwd"}'
```

Response: **403 Forbidden**
```json
{
    "status": 403,
    "title": "Path Traversal Blocked",
    "detail": "Access denied: path '/data/documents/../etc/passwd' contains '..' traversal component"
}
```

**Path outside `allowed_local_base_dir`** — rejected after canonicalization:

```bash
curl -s -X POST "http://127.0.0.1:8087/cf/file-parser/v1/parse-local" \
  -H "Content-Type: application/json" \
  -d '{"file_path": "/etc/hostname"}'
```

Response: **403 Forbidden**
```json
{
    "status": 403,
    "title": "Path Traversal Blocked",
    "detail": "Access denied: '/etc/hostname' is outside the allowed base directory"
}
```

For additional endpoints, see <http://127.0.0.1:8087/cf/docs>.
