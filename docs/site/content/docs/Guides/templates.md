---
title: "Templates"
date: 2026-05-19
weight: 10
summary: "Rendering HTML templates with MiniJinja"
---

### MiniJinja Syntax

Bolt uses MiniJinja, a Jinja2-compatible template engine.

**templates/layout.html:**
```html
<!DOCTYPE html>
<html>
<head>
    <title>{{ title }}</title>
</head>
<body>
    <header>
        <h1>{{ title }}</h1>
    </header>
    
    <main>
        {% block content %}{% endblock %}
    </main>
    
    <footer>
        <p>&copy; {{ year }}</p>
    </footer>
</body>
</html>
```

**templates/home.html:**
```html
{% extends "layout.html" %}

{% block content %}
    <p>Welcome, {{ user.name }}!</p>
    
    <h2>Your Items</h2>
    <ul>
    {% for item in items %}
        <li>{{ item.name }} - ${{ item.price }}</li>
    {% endfor %}
    </ul>
    
    {% if user.admin %}
        <a href="/admin">Admin Panel</a>
    {% endif %}
{% endblock %}
```

### Rendering Templates

```ring
@get("/", func {
    html = $bolt.renderFile("templates/home.html", [
        :title = "Welcome",
        :year = 2024,
        :user = [
            :name = "John",
            :admin = true
        ],
        :items = [
            [:name = "Widget", :price = 9.99],
            [:name = "Gadget", :price = 19.99]
        ]
    ])
    $bolt.send(html)
})
```

### Inline Templates

```ring
@get("/greeting/:name", func {
    html = $bolt.render("<h1>Hello, {{ name }}!</h1>", [
        :name = $bolt.param("name")
    ])
    $bolt.send(html)
})
```

### Security Contract

- Autoescaping is ON for every template extension (HTML escaping of all `{{ value }}` output). Use MiniJinja's `|safe` filter only for trusted HTML.
- `{% include %}` names are confined to the template's own directory: absolute names, `..`, and NUL bytes are rejected. On Unix, any symlink component in an include path is refused, even one that points inside the template directory; includes are opened through a directory-fd walk (`openat` with `O_NOFOLLOW` per component), so a component swapped in after the confinement check is still refused. On non-Unix platforms (Windows), includes are read by name behind the same confinement checks: symlink and reparse-point components are refused, the canonicalized file must stay under the canonicalized template directory, and on Windows the final file is opened without following a reparse point and its opened-handle final path is verified to stay under the base before any bytes are read. Keep template directories under trusted deployment control: includes can load any file placed inside them.
- `..` components and NUL bytes in the template file path are rejected. Absolute paths are allowed by design: never pass user input as the template path.
