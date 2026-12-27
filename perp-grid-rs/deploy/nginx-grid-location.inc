# Unified Nginx location block for perp-grid-rs (replaces the 4 legacy Python
# grid includes: hl/bulk/ondo/arcus, while keeping the existing portal `/` intact).
#
# Exact matches (`location =`) take precedence over `location ^~ /grid/`, so all
# legacy per-venue bookmarks & homepage portal links redirect cleanly to `/grid/`.
# Because perp-grid-rs's embedded UI uses relative `./api/` paths, no fragile
# `sub_filter` rewrites are needed.

location = /grid { return 308 /grid/; }
location = /grid/hl { return 308 /grid/; }
location = /grid/hl/ { return 308 /grid/; }
location = /grid/bulk { return 308 /grid/; }
location = /grid/bulk/ { return 308 /grid/; }
location = /grid/ondo { return 308 /grid/; }
location = /grid/ondo/ { return 308 /grid/; }
location = /grid/arcus { return 308 /grid/; }
location = /grid/arcus/ { return 308 /grid/; }

# Optionally include nginx-grid-ui.inc here for UI updates without restarting the engine.
location ^~ /grid/ {
    if ($entropy_grid_origin_allowed = 0) {
        return 403;
    }
    auth_basic "Entropy Grid";
    auth_basic_user_file /etc/nginx/entropy-grid.htpasswd;
    auth_delay 1s;
    client_max_body_size 128k;
    access_log off;

    proxy_pass http://127.0.0.1:8789/;
    proxy_http_version 1.1;
    proxy_set_header Host 127.0.0.1:8789;
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto https;
    proxy_set_header Authorization "";
    proxy_set_header Connection "";
    proxy_read_timeout 180s;
}
