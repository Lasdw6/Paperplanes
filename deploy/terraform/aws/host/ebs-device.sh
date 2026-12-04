# Parse the first 32 bytes of the vendor-specific page in a raw NVMe Identify
# Controller response. Amazon's ebsnvme-id reads the name from this page.
ebs_device_name() {
    dd bs=1 skip=3072 count=32 status=none | tr -d '\000 '
}

is_sandbox_ebs() {
    local mapping
    mapping="$(ebs_device_name)" || return
    [[ "$mapping" == /dev/sdf || "$mapping" == sdf ]]
}
