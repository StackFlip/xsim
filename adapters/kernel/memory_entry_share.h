/* Share-flavour permission decision for mach_make_memory_entry_64.
 * XNU xnu-12377.1.9 vm_memory_entry.c:711-726,755-768: with VM_PROT_IS_MASK
 * the caller asks for whichever of its protections the range has; the entry
 * gets protections & cur_prot and the call fails with KERN_PROTECTION_FAILURE
 * only when nothing is left. Without it the range must have every requested
 * protection. The backend below still shares only a mapping that is already
 * shared on Linux; a private range stays KERN_NOT_SUPPORTED.
 * Constants: vm_prot.h:111-158, memory_object_types.h:440-446. */
#ifndef XSIM_MEMORY_ENTRY_SHARE_H
#define XSIM_MEMORY_ENTRY_SHARE_H
#define XSIM_PROT_ALL 0x7u
#define XSIM_PROT_IS_MASK 0x40u
#define XSIM_MEM_USE_DATA_ADDR 0x100000u
#define XSIM_MEM_VM_SHARE 0x400000u
static inline int xsim_share_flags_supported(unsigned int permission) {
	return (permission & ~(XSIM_PROT_ALL | XSIM_PROT_IS_MASK | XSIM_MEM_USE_DATA_ADDR)) == XSIM_MEM_VM_SHARE;
}
/* 1 and *granted on success; 0 means KERN_PROTECTION_FAILURE. */
static inline int xsim_share_grant(unsigned int permission, unsigned int region_prot, unsigned int *granted) {
	unsigned int want = permission & XSIM_PROT_ALL;
	if (permission & XSIM_PROT_IS_MASK) {
		want &= region_prot;
		if (!want) return 0;
	} else if ((region_prot & want) != want) {
		return 0;
	}
	*granted = want;
	return 1;
}
#endif
