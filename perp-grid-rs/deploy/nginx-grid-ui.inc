# Optional static UI alongside nginx-grid-location.inc. Keep its access controls in sync.
# Before enabling and after UI changes, from the repository root:
# install -D -m 0644 perp-grid-rs/crates/grid-web/src/ui.html /var/www/entropy-panels/grid.html
location = /grid/ {
    if ($entropy_grid_origin_allowed = 0) {
        return 403;
    }
    auth_basic "Entropy Grid";
    auth_basic_user_file /etc/nginx/entropy-grid.htpasswd;
    auth_delay 1s;
    client_max_body_size 128k;
    access_log off;

    root /var/www/entropy-panels;
    try_files /grid.html =404;
    add_header Cache-Control "no-store, no-cache, must-revalidate" always;
}
