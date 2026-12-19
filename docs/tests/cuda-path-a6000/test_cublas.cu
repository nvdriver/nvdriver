// cuBLAS path verification on the nvidia_rs module: sgemm against a CPU reference.
#include <cstdio>
#include <cstdlib>
#include <cmath>
#include <cublas_v2.h>
#include <cuda_runtime.h>

#define CK(x) do { int e_ = (x); if (e_ != 0) { \
  printf("FAIL %s (line %d): cublasStatus %d\n", #x, __LINE__, e_); return 1; } } while (0)

static void cblas_ref(const float *A, const float *B, float *C, int M, int K, int N) {
  for (int i = 0; i < M; i++)
    for (int j = 0; j < N; j++) {
      float s = 0.0f;
      for (int k = 0; k < K; k++) s += A[i * K + k] * B[k * N + j];
      C[i * N + j] = s;
    }
}

int main(void) {
  const int M = 64, K = 64, N = 64;
  size_t sa = (size_t)M * K, sb = (size_t)K * N, sc = (size_t)M * N;
  float *ha = (float *)malloc(sa * sizeof(float));
  float *hb = (float *)malloc(sb * sizeof(float));
  float *hc = (float *)malloc(sc * sizeof(float));
  float *hr = (float *)malloc(sc * sizeof(float));
  for (size_t i = 0; i < sa; i++) ha[i] = (float)((i * 37) % 101) / 100.0f - 0.5f;
  for (size_t i = 0; i < sb; i++) hb[i] = (float)((i * 53) % 97) / 100.0f - 0.5f;

  float *A, *B, *C;
  if (cudaMalloc(&A, sa * sizeof(float)) != cudaSuccess) { printf("FAIL cudaMalloc A\n"); return 1; }
  if (cudaMalloc(&B, sb * sizeof(float)) != cudaSuccess) { printf("FAIL cudaMalloc B\n"); return 1; }
  if (cudaMalloc(&C, sc * sizeof(float)) != cudaSuccess) { printf("FAIL cudaMalloc C\n"); return 1; }
  cudaMemcpy(A, ha, sa * sizeof(float), cudaMemcpyHostToDevice);
  cudaMemcpy(B, hb, sb * sizeof(float), cudaMemcpyHostToDevice);
  cudaMemset(C, 0, sc * sizeof(float));

  cublasHandle_t h;
  CK(cublasCreate(&h));
  const float alpha = 1.0f, beta = 0.0f;
  CK(cublasSgemm(h, CUBLAS_OP_N, CUBLAS_OP_N, N, M, K, &alpha, B, N, A, K, &beta, C, N));
  CK(cublasDestroy(h));
  if (cudaDeviceSynchronize() != cudaSuccess) { printf("FAIL sync\n"); return 1; }
  cudaMemcpy(hc, C, sc * sizeof(float), cudaMemcpyDeviceToHost);
  cblas_ref(ha, hb, hr, M, K, N);

  double maxerr = 0.0;
  int ok = 1;
  for (size_t i = 0; i < sc; i++) {
    double e = fabs((double)hc[i] - (double)hr[i]);
    double scale = fabs((double)hr[i]) + 1.0;
    if (e / scale > maxerr) maxerr = e / scale;
    if (e / scale > 1e-4) ok = 0;
  }
  printf("cublasSgemm 64x64x64 vs CPU reference: %s (max rel err %.3g)\n",
         ok ? "PASS" : "FAIL", maxerr);
  cudaFree(A); cudaFree(B); cudaFree(C);
  free(ha); free(hb); free(hc); free(hr);
  printf("%s\n", ok ? "PASS" : "FAIL");
  return ok ? 0 : 1;
}
