# Nginx location block for perp-vol-rs (embedded UI uses relative `./api/` paths).

location = /vol { return 308 /vol/; }

# Optionally include nginx-vol-ui.inc here for UI updates without restarting the engine.
location ^~ /vol/ {
    if ($entropy_grid_origin_allowed = 0) {
        return 403;
    }
    auth_basic "Entropy Vol";
    auth_basic_user_file /etc/nginx/entropy-grid.htpasswd;
    auth_delay 1s;
    client_max_body_size 128k;
    access_log off;

    proxy_pass http://127.0.0.1:8795/;
    proxy_http_version 1.1;
    proxy_set_header Host 127.0.0.1:8795;
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto https;
    proxy_set_header Authorization "";
    proxy_set_header Connection "";
    proxy_read_timeout 180s;
}
