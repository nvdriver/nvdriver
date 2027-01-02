/* Compile-time JSON strings for the reports of the CUDA parity tools. */
#ifndef CUDA_JSON_STRING_H
#define CUDA_JSON_STRING_H

/* JSON_STRING("f(\"x\")") is "\"f(\\\"x\\\")\"": the literal with its quotes, and every " and \ in it
 * escaped, so printing it with %s gives a JSON string. In a CHECK macro use JSON_STRING(#expr), so that
 * a checked call with a string argument, like cuModuleGetFunction(&fn, mod, "name"), stays valid JSON. */
#define JSON_STRING_LITERAL(literal) #literal
#define JSON_STRING(literal) JSON_STRING_LITERAL(literal)

#endif
