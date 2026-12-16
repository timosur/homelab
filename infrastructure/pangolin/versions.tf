terraform {
  required_version = ">= 1.9.0, < 2.0.0"

  required_providers {
    hcloud = {
      source  = "hetznercloud/hcloud"
      version = "~> 1.71"
    }
  }

  # Partial configuration: supply the real values with
  #   terraform init -backend-config=backend.hcl
  # (see backend.hcl.example and README.md).
  backend "azurerm" {}
}

# The API token is read from the HCLOUD_TOKEN environment variable only.
provider "hcloud" {}
