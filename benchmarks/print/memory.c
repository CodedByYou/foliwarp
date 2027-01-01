#include <libproc.h>
#include <sys/resource.h>
#include <stdlib.h>
#include <stdio.h>
#include <unistd.h>
#include <stdint.h>
static uint64_t footprint(int pid,int level){
 if(pid<=0||pid==getpid()||level>12)return 0;
 struct rusage_info_v2 r={0};
 if(proc_pid_rusage(pid,RUSAGE_INFO_V2,(rusage_info_t*)&r)!=0)return 0;
 uint64_t total=r.ri_phys_footprint;
 pid_t child[128]={0};
 int n=proc_listchildpids(pid,child,sizeof(child));
 for(int i=0;i<n&&i<128&&child[i]>0;i++)total+=footprint(child[i],level+1);
 return total;
}
int main(int argc,char**argv){
 if(argc!=2)return 1;
 int pid=atoi(argv[1]);
 while(1){
  uint64_t n=footprint(pid,0);
  if(!n) return 0;
  printf("%llu\n",(unsigned long long)n);
  fflush(stdout);
  usleep(10000);
 }
}
