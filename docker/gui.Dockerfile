# syntax=docker/dockerfile:1
# Builds the Sophox query GUI (the wikidata-query-gui directory, a Grunt project) into static files served by nginx.
# Build context: wikidata-query-gui/. Ignored files: docker/gui.Dockerfile.dockerignore.
#   docker build -f docker/gui.Dockerfile -t sophox/gui:local wikidata-query-gui
#
# Pins: base images are pinned by tag; on the server also pin the digests, e.g.
#   docker buildx imagetools inspect node:24.24.0-alpine3.25   (then FROM node:24.24.0-alpine3.25@sha256:...)
# npm ci installs exactly what package-lock.json says, so the lock file must be committed in the GUI repo.

FROM node:24.24.0-alpine3.25 AS build
# Some dependencies (grunt-merge-i18n) are git URLs.
RUN apk add --no-cache git bash
WORKDIR /app
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY . .
# The build script is `grunt build` (clean, then less, copy, concat, cssmin, uglify, filerev, usemin, htmlmin, merge-i18n).
# It writes the site to /app/build.
RUN npm run build

FROM nginxinc/nginx-unprivileged:1.31.7-alpine3.24
COPY <<'EOF' /etc/nginx/conf.d/default.conf
server {
    listen 8080;
    root /usr/share/nginx/html;
    index index.html;
    server_tokens off;
    gzip on;
    gzip_types text/css application/javascript application/json image/svg+xml;
    add_header X-Content-Type-Options nosniff always;
    # grunt-filerev renames js/*.js and css/*.css to name.<20 hex digits of md5>.ext, so those never change.
    location ~ "\.[0-9a-f]{20}\.(js|css)$" {
        add_header Cache-Control "public, max-age=31536000, immutable";
        add_header X-Content-Type-Options nosniff always;
    }
    location / {
        try_files $uri $uri/ =404;
        # index.html, custom-config.json and everything else without a hash is revalidated on every load.
        add_header Cache-Control "no-cache";
        add_header X-Content-Type-Options nosniff always;
    }
}
EOF
COPY --from=build /app/build /usr/share/nginx/html
EXPOSE 8080
