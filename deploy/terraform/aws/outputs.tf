output "host" {
  description = "Instance identifiers and the data origin to register with the hosted console."
  value = {
    instance_id = aws_instance.host.id
    private_ip  = aws_instance.host.private_ip
    zone        = aws_instance.host.availability_zone
    endpoint    = var.deployment.endpoint.mode
    data_origin = local.data_origin
  }
}
