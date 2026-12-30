---
hide:
  - toc
---

# r7 Gateway Configuration Editor

Write your `routes.yaml` here and get autocomplete for every built-in filter and predicate. The editor checks
the file against r7's schema as you type. The gateway checks more when it starts: it also rejects unknown
filter names, which the schema has to allow because you may have plug-ins of your own.

<iframe
src="/editor-app/index.html"
style="width: 100%; height: 80vh; min-height: 600px; border: 1px solid #303030; border-radius: 8px; margin-top: 1rem; background: #1e1e1e;"
title="r7 Config Editor"
allowfullscreen>
</iframe>

## How to use this editor

- **Autocomplete:** press `Ctrl + Space` to see the properties you can use.
- **Validation:** syntax and schema errors are marked as you type.
- **Your work is saved** in the browser's local storage.
