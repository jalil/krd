# Usage: bash lab/repaired.sh gpu-1
kubectl patch node "$1" --subresource=status -p '{"status":{"conditions":[
  {"type":"GpuError","status":"False","reason":"Repaired","message":"checked by a person"},
  {"type":"GpuWarning","status":"False","reason":"Repaired","message":"checked by a person"}]}}'
