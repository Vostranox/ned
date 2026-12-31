# Name the bucket after the project.
resource "aws_s3_bucket" "assets" {
  bucket = "project-assets"
}
