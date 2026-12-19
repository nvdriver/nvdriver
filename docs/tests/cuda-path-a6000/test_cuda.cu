// CUDA path verification on the nvidia_rs module: device properties,
// kernel launch (saxpy), and UVM managed memory with a kernel over it.
#include <cstdio>
#include <cuda_runtime.h>

#define CK(x) do { cudaError_t e_ = (x); if (e_ != cudaSuccess) { \
  printf("FAIL %s (line %d): %s\n", #x, __LINE__, cudaGetErrorString(e_)); return 1; } } while (0)

__global__ void saxpy(const float *x, float *y, float a, int n) {
  int i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i < n) y[i] = a * x[i] + y[i];
}

__global__ void addone(float *p, int n) {
  int i = blockIdx.x * blockDim.x + threadIdx.x;
  if (i < n) p[i] += 1.0f;
}

int main(void) {
  int count = 0;
  CK(cudaGetDeviceCount(&count));
  printf("device count: %d\n", count);
  if (count < 1) { printf("FAIL: no CUDA devices\n"); return 1; }

  cudaDeviceProp p;
  CK(cudaGetDeviceProperties(&p, 0));
  int rt = 0, drv = 0;
  cudaRuntimeGetVersion(&rt);
  cudaDriverGetVersion(&drv);
  printf("name=%s compute=%d.%d SMs=%d globalMem=%.0fMiB busWidth=%d ECC=%d\n",
         p.name, p.major, p.minor, p.multiProcessorCount,
         p.totalGlobalMem / 1048576.0, p.memoryBusWidth, p.ECCEnabled);
  printf("runtime=%d driver=%d concurrentKernels=%d asyncEngineCount=%d\n",
         rt, drv, p.concurrentKernels, p.asyncEngineCount);

  const int N = 1 << 20;
  float *x = nullptr, *y = nullptr;
  CK(cudaMalloc(&x, (size_t)N * sizeof(float)));
  CK(cudaMalloc(&y, (size_t)N * sizeof(float)));
  CK(cudaMemset(x, 0x3f, (size_t)N * sizeof(float)));  // 0x3f3f3f3f ~ 0.0185185
  CK(cudaMemset(y, 0x00, (size_t)N * sizeof(float)));
  saxpy<<<(N + 255) / 256, 256>>>(x, y, 2.0f, N);
  CK(cudaGetLastError());
  CK(cudaDeviceSynchronize());
  float hx[4], hy[4];
  CK(cudaMemcpy(hx, x, sizeof(hx), cudaMemcpyDeviceToHost));
  CK(cudaMemcpy(hy, y, sizeof(hy), cudaMemcpyDeviceToHost));
  int ok = 1;
  for (int i = 0; i < 4; i++) if (hy[i] != 2.0f * hx[i]) ok = 0;
  printf("saxpy kernel: %s (x[0]=%.7g y[0]=%.7g expect %.7g)\n",
         ok ? "PASS" : "FAIL", hx[0], hy[0], 2.0f * hx[0]);

  float *m = nullptr;
  CK(cudaMallocManaged(&m, 256 * sizeof(float)));
  for (int i = 0; i < 256; i++) m[i] = (float)i;
  CK(cudaDeviceSynchronize());
  addone<<<1, 256>>>(m, 256);
  CK(cudaGetLastError());
  CK(cudaDeviceSynchronize());
  int mok = 1;
  for (int i = 0; i < 256; i++) if (m[i] != (float)i + 1.0f) mok = 0;
  printf("UVM managed memory + kernel: %s\n", mok ? "PASS" : "FAIL");

  CK(cudaFree(m));
  CK(cudaFree(x));
  CK(cudaFree(y));
  printf("%s\n", (ok && mok) ? "ALL PASS" : "FAILURES");
  return (ok && mok) ? 0 : 1;
}
