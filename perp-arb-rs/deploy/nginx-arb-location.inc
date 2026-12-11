# Include inside the taoli.coinfetcher.xyz HTTPS server.
# Serves the lightweight read-only perp-arb-rs dashboard under /arb/ behind the
# same Basic Auth credentials as the existing portal and grid consoles.

location = /arb {
    return 308 /arb/;
}

location ^~ /arb/ {
    if ($entropy_grid_origin_allowed = 0) {
        return 403;
    }
    auth_basic "Entropy";
    auth_basic_user_file /etc/nginx/entropy-grid.htpasswd;
    auth_delay 1s;
    access_log off;

    proxy_pass http://127.0.0.1:9101/;
    proxy_http_version 1.1;
    proxy_set_header Host 127.0.0.1:9101;
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto https;
    proxy_set_header Authorization "";
    proxy_read_timeout 30s;
}
