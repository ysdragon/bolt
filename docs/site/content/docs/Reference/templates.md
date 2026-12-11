---
title: "Templates"
date: 2026-05-19
weight: 12
summary: "Render inline templates, template strings, and template files with MiniJinja"
---

### $bolt.render(cTemplate, aData)
Render inline template string and send as response.

```ring
@get("/", func {
    $bolt.render("<h1>{{ title }}</h1>", [:title = "Hello"])
})
```

### $bolt.renderTemplate(cTemplate, aData)
Render template string and return the result (does not send).

```ring
html = $bolt.renderTemplate("<h1>{{ title }}</h1>", [:title = "Hello"])
```

### $bolt.renderFile(cFilepath, aData)
Render template from file and send as response.

```ring
@get("/", func {
    $bolt.renderFile("templates/home.html", [:user = "John"])
})
```

**Template Syntax (MiniJinja):**
```html
<h1>{{ title }}</h1>

{% for item in items %}
    <li>{{ item.name }}</li>
{% endfor %}

{% if user %}
    <p>Welcome, {{ user }}!</p>
{% endif %}
```

**Security contract:**
- Autoescaping is ON for every template extension (HTML escaping of all `{{ value }}` output). Use MiniJinja's `|safe` filter only for trusted HTML.
- `{% include %}` names are confined to the template's own directory: absolute names, `..`, and NUL bytes are rejected. On Unix, any symlink component in an include path is refused, even one that points inside the template directory; includes are opened through a directory-fd walk (`openat` with `O_NOFOLLOW` per component), so a component swapped in after the confinement check is still refused. On non-Unix platforms (Windows), includes are read by name behind the same confinement checks: symlink and reparse-point components are refused, the canonicalized file must stay under the canonicalized template directory, and on Windows the final file is opened without following a reparse point and its opened-handle final path is verified to stay under the base before any bytes are read. Keep template directories under trusted deployment control: includes can load any file placed inside them.
- `..` components and NUL bytes in the template file path are rejected. Absolute paths are allowed by design: never pass user input as the template path.
