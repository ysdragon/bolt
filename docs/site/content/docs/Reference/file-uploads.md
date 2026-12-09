---
title: "File Uploads"
date: 2026-05-19
weight: 10
summary: "Handle uploaded files, save to disk, and inspect file metadata"
---

### $bolt.filesCount()
Get number of uploaded files.

```ring
count = $bolt.filesCount()
```

### $bolt.file(nIndex)
Get uploaded file by index (1-based). Returns a list with `:name`, `:field`, `:type`, `:size`.

```ring
f = $bolt.file(1)
? f[:name]   # "photo.jpg"
? f[:field]  # "avatar"
? f[:type]   # "image/jpeg"
? f[:size]   # 102400
```

### $bolt.files()
Get all uploaded files as a list of file lists.

```ring
aFiles = $bolt.files()
for f in aFiles
    ? f[:name]
next
```

### $bolt.fileByField(cName)
Get first file matching a form field name.

```ring
f = $bolt.fileByField("avatar")
? f[:name]
```

### $bolt.fileSave(nIndex, cPath)
Save uploaded file to disk. Returns 1 on success.

```ring
f = $bolt.file(1)
$bolt.fileSave(1, "./uploads/" + f[:name])
```

**Security contract:** path traversal (`..`) and absolute paths are rejected. The parent directory is canonicalized and confined to the working directory. On Unix the write is anchored to an open handle on the working directory and each parent component is opened relative to that handle without following symlinks, so an ancestor directory swapped for a symlink after the confinement check is refused instead of followed. On Windows the target is opened without following it and checked for being a reparse point before any bytes are written; because there is no handle-relative path walk on Windows, the working directory tree must not be writable by untrusted users. A symlink at the target file name itself is also refused: on Unix the final file is opened without following symlinks, so the kernel rejects it instead of writing through it. Targets with multiple hard links are also refused before truncation or writing.

**Example: Handle file upload**
```ring
@post("/upload", func {
    if $bolt.filesCount() > 0
        for i = 1 to $bolt.filesCount()
            f = $bolt.file(i)
            $bolt.fileSave(i, "./uploads/" + f[:name])
        next
        $bolt.json([:uploaded = $bolt.filesCount()])
    else
        $bolt.badRequest("No files uploaded")
    ok
})
```
