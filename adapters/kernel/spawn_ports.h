#ifndef XSIM_SPAWN_PORTS_H
#define XSIM_SPAWN_PORTS_H
#include <stddef.h>
typedef long (*xsim_spawn_backend)(int *,const char *,const void *,char **,char **);
long xsim_spawn_ports_invoke(xsim_spawn_backend,int *,const char *,const void *,char **,char **);
#endif
