# Include once inside the taoli HTTPS virtual host. No response caching.
gzip on;
gzip_vary on;
gzip_min_length 1024;
gzip_comp_level 4;
gzip_types application/json application/javascript text/css;
