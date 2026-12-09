// Bolt Framework
// A blazing-fast HTTP framework for Ring
// Copyright (c) 2026, Youssef Saeed

// Bolt homepage template
$bolt_homepage_template = `<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <meta name="color-scheme" content="dark">
    <title>{{ name }} v{{ version }}</title>
    <meta name="description" content="{{ description }}">
    <link rel="icon" type="image/svg+xml" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 64 64'%3E%3Cdefs%3E%3ClinearGradient id='g' x1='0' y1='0' x2='64' y2='64' gradientUnits='userSpaceOnUse'%3E%3Cstop stop-color='%2300D2FF'/%3E%3Cstop offset='1' stop-color='%23007BFF'/%3E%3C/linearGradient%3E%3C/defs%3E%3Ccircle cx='32' cy='32' r='29.5' fill='none' stroke='url(%23g)' stroke-width='3'/%3E%3Cg transform='translate(16 16) scale(1.3333)' fill='none' stroke='url(%23g)' stroke-width='2.2' stroke-linecap='round' stroke-linejoin='round'%3E%3Cpath d='M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z'/%3E%3C/g%3E%3C/svg%3E">
    <style>
        :root {
            --bg: #050810;
            --surface: #0a0f1e;
            --text: #f2f7ff;
            --text-muted: #8b9bb5;
            --volt: #00d2ff;
            --volt-deep: #007bff;
            --spark: #9be8ff;
            --border: rgba(0, 210, 255, 0.16);
        }

        * { margin: 0; padding: 0; box-sizing: border-box; }

        html, body { min-height: 100%; }

        body {
            min-height: 100vh;
            display: flex;
            flex-direction: column;
            align-items: center;
            justify-content: center;
            padding: 56px 20px;
            overflow-x: hidden;
            background: var(--bg);
            color: var(--text);
            font-family: "Work Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
            -webkit-font-smoothing: antialiased;
            text-rendering: optimizeLegibility;
        }

        body::before,
        body::after {
            content: "";
            position: fixed;
            inset: 0;
            pointer-events: none;
        }

        body::before {
            z-index: -2;
            background:
                radial-gradient(640px 430px at 50% 34%, rgba(0, 123, 255, 0.32), transparent 70%),
                radial-gradient(520px 320px at 82% 84%, rgba(0, 210, 255, 0.12), transparent 72%);
        }

        body::after {
            z-index: -1;
            background-image:
                linear-gradient(rgba(255, 255, 255, 0.035) 1px, transparent 1px),
                linear-gradient(90deg, rgba(255, 255, 255, 0.035) 1px, transparent 1px);
            background-size: 64px 64px;
            -webkit-mask-image: radial-gradient(ellipse at center, #000 18%, transparent 74%);
            mask-image: radial-gradient(ellipse at center, #000 18%, transparent 74%);
        }

        .orbits {
            position: fixed;
            inset: 0;
            z-index: -1;
            overflow: hidden;
            pointer-events: none;
        }

        .orbit {
            position: absolute;
            top: 50%;
            left: 50%;
            border: 1px solid var(--border);
            border-radius: 50%;
            transform: translate(-50%, -50%);
        }

        .orbit-1 { width: 620px; height: 620px; opacity: 0.55; }
        .orbit-2 { width: 920px; height: 920px; opacity: 0.32; }
        .orbit-3 { width: 1180px; height: 1180px; opacity: 0.18; }

        .page {
            position: relative;
            width: 100%;
            max-width: 680px;
            text-align: center;
        }

        .logo {
            display: block;
            width: 96px;
            height: 96px;
            margin: 0 auto 24px;
            filter: drop-shadow(0 0 32px rgba(0, 210, 255, 0.42));
        }

        .eyebrow {
            margin-bottom: 18px;
            color: var(--text-muted);
            font-size: 12px;
            font-weight: 600;
            letter-spacing: 0.18em;
            text-transform: uppercase;
        }

        h1 {
            margin-bottom: 14px;
            color: var(--text);
            font-size: clamp(3.6rem, 11vw, 5.4rem);
            font-weight: 700;
            line-height: 0.92;
            letter-spacing: -0.045em;
        }

        .version {
            display: inline-flex;
            align-items: center;
            margin-bottom: 24px;
            padding: 6px 18px;
            border: 1px solid rgba(0, 210, 255, 0.28);
            border-radius: 999px;
            background: rgba(0, 210, 255, 0.08);
            color: var(--spark);
            font-size: 14px;
            font-weight: 600;
            letter-spacing: 0.04em;
        }

        .description {
            max-width: 540px;
            margin: 0 auto 32px;
            color: var(--text-muted);
            font-size: clamp(1rem, 2.2vw, 1.125rem);
            line-height: 1.65;
        }

        .button {
            display: inline-flex;
            align-items: center;
            gap: 10px;
            padding: 14px 30px;
            border-radius: 12px;
            background: linear-gradient(135deg, var(--volt), var(--volt-deep));
            box-shadow: 0 10px 30px rgba(0, 123, 255, 0.28);
            color: #021018;
            font-size: 15px;
            font-weight: 700;
            text-decoration: none;
            transition: transform 160ms ease, box-shadow 160ms ease;
        }

        .button:hover {
            transform: translateY(-2px);
            box-shadow: 0 16px 38px rgba(0, 123, 255, 0.36);
        }

        .button svg {
            width: 17px;
            height: 17px;
            fill: none;
            stroke: currentColor;
            stroke-width: 2;
            stroke-linecap: round;
            stroke-linejoin: round;
        }

        .button:focus-visible,
        .footer a:focus-visible {
            outline: 2px solid var(--volt);
            outline-offset: 3px;
            border-radius: 6px;
        }

        .footer {
            margin-top: 52px;
            color: #64748b;
            font-size: 13px;
            line-height: 1.7;
            text-align: center;
        }

        .footer p + p { margin-top: 4px; }

        .footer a {
            color: var(--spark);
            text-decoration: none;
            border-bottom: 1px solid transparent;
            transition: color 160ms ease, border-color 160ms ease;
        }

        .footer a:hover {
            color: var(--volt);
            border-bottom-color: currentColor;
        }

        @media (max-width: 640px) {
            body { padding: 40px 18px; }
            .logo { width: 80px; height: 80px; margin-bottom: 20px; }
            .orbit-1 { width: 440px; height: 440px; }
            .orbit-2 { width: 700px; height: 700px; }
            .footer { margin-top: 40px; }
        }

        @media (prefers-reduced-motion: reduce) {
            .button,
            .footer a { transition: none; }
            .button:hover { transform: none; }
        }
    </style>
</head>
<body>
    <div class="orbits" aria-hidden="true">
        <span class="orbit orbit-1"></span>
        <span class="orbit orbit-2"></span>
        <span class="orbit orbit-3"></span>
    </div>

    <main class="page">
        <svg class="logo" viewBox="0 0 64 64" role="img" aria-label="{{ name }} logo" xmlns="http://www.w3.org/2000/svg">
            <defs>
                <linearGradient id="bolt-grad" gradientUnits="userSpaceOnUse" x1="4" y1="4" x2="60" y2="60">
                    <stop offset="0" stop-color="#00D2FF"/>
                    <stop offset="1" stop-color="#007BFF"/>
                </linearGradient>
            </defs>
            <circle cx="32" cy="32" r="29.5" fill="none" stroke="url(#bolt-grad)" stroke-width="3"/>
            <g transform="translate(16 16) scale(1.3333)" fill="none" stroke="url(#bolt-grad)" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
                <path d="M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z"/>
            </g>
        </svg>

        <p class="eyebrow">Ring web framework</p>
        <h1>{{ name }}</h1>
        <div class="version">v{{ version }}</div>
        <p class="description">{{ description }}</p>

{% if has_docs %}
        <a class="button" href="/docs">API Documentation<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12h14"/><path d="m12 5 7 7-7 7"/></svg></a>
{% endif %}
    </main>

    <footer class="footer">
        <p>Built with <a href="https://github.com/ysdragon/bolt">{{ name }}</a> by <a href="https://github.com/{{ developer }}">{{ developer }}</a></p>
        <p>© 2026 Youssef Saeed ({{ developer }}). All rights reserved.</p>
    </footer>
</body>
</html>`